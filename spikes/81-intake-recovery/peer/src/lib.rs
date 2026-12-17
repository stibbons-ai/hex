//! The controlled consumer peer of spike #81 and the adapter that reaches it.
//!
//! Wire protocol, one line each way over TCP on loopback: the consumer sends
//! `DELIVER <DocumentReceivedId>`; the peer answers `OK`, `RETRY` or `REJECT`, or holds
//! the connection open without answering. The peer records every attempt and never
//! deduplicates, so a repeated external effect stays visible.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use application::{ConsumeCause, ConsumeError, DocumentReceived, DocumentReceivedConsumer};

/// Adapter: hands a DocumentReceived to the peer with a bounded connect and reply deadline.
pub struct PeerConsumer {
    addr: SocketAddr,
    deadline: Duration,
}

impl PeerConsumer {
    pub fn new(addr: SocketAddr, deadline: Duration) -> Self {
        Self { addr, deadline }
    }
}

impl DocumentReceivedConsumer for PeerConsumer {
    fn consume(&self, event: &DocumentReceived) -> Result<(), ConsumeError> {
        let mut stream = TcpStream::connect_timeout(&self.addr, self.deadline)
            .map_err(|_| ConsumeError::Retryable(ConsumeCause::Unavailable))?;
        let io = |_| ConsumeError::Uncertain(ConsumeCause::Protocol);
        stream.set_read_timeout(Some(self.deadline)).map_err(io)?;
        stream.set_write_timeout(Some(self.deadline)).map_err(io)?;
        writeln!(stream, "DELIVER {}", event.id).map_err(io)?;
        let mut reply = String::new();
        match BufReader::new(stream).read_line(&mut reply) {
            Ok(_) => match reply.trim_end() {
                "OK" => Ok(()),
                "RETRY" => Err(ConsumeError::Retryable(ConsumeCause::Unavailable)),
                "REJECT" => Err(ConsumeError::Permanent(ConsumeCause::Refused)),
                _ => Err(ConsumeError::Uncertain(ConsumeCause::Protocol)),
            },
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                Err(ConsumeError::Uncertain(ConsumeCause::Timeout))
            }
            Err(_) => Err(ConsumeError::Uncertain(ConsumeCause::Protocol)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reply {
    Ok,
    Retry,
    Reject,
    /// Never answer; the attempt ends when the consumer gives up or dies.
    Hold,
}

#[derive(Debug, Clone)]
pub struct Delivery {
    pub event: String,
    /// The peer wrote `OK`: the external effect happened.
    pub completed: bool,
}

#[derive(Default)]
struct State {
    default: Option<Reply>,
    scripts: HashMap<String, VecDeque<Reply>>,
    log: Vec<Delivery>,
}

/// The controlled peer, listening on an ephemeral loopback port for the life of the process.
#[derive(Clone)]
pub struct Peer {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
}

impl Peer {
    pub fn start(default: Reply) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let peer = Self {
            addr: listener.local_addr()?,
            state: Arc::new(Mutex::new(State {
                default: Some(default),
                ..State::default()
            })),
        };
        let state = peer.state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = state.clone();
                std::thread::spawn(move || serve(stream, &state));
            }
        });
        Ok(peer)
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Reply for attempts without a script entry.
    pub fn set_default(&self, reply: Reply) {
        self.state.lock().unwrap().default = Some(reply);
    }

    /// Replies for the next attempts of one handoff, in order, before the default applies.
    pub fn script(&self, event: impl ToString, replies: &[Reply]) {
        self.state
            .lock()
            .unwrap()
            .scripts
            .insert(event.to_string(), replies.iter().copied().collect());
    }

    pub fn deliveries(&self) -> Vec<Delivery> {
        self.state.lock().unwrap().log.clone()
    }

    /// Answered `OK` attempts per handoff, counted without deduplication.
    pub fn completions(&self, event: impl ToString) -> usize {
        self.count(event, |d| d.completed)
    }

    pub fn attempts(&self, event: impl ToString) -> usize {
        self.count(event, |_| true)
    }

    fn count(&self, event: impl ToString, keep: impl Fn(&Delivery) -> bool) -> usize {
        let event = event.to_string();
        let state = self.state.lock().unwrap();
        state
            .log
            .iter()
            .filter(|d| d.event == event && keep(d))
            .count()
    }
}

fn serve(stream: TcpStream, state: &Mutex<State>) {
    let mut reader = BufReader::new(&stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let Some(event) = line.trim_end().strip_prefix("DELIVER ") else {
        return;
    };
    let (reply, index) = {
        let mut s = state.lock().unwrap();
        let scripted = s.scripts.get_mut(event).and_then(VecDeque::pop_front);
        let reply = scripted.or(s.default).unwrap_or(Reply::Hold);
        s.log.push(Delivery {
            event: event.to_owned(),
            completed: false,
        });
        (reply, s.log.len() - 1)
    };
    let answer = match reply {
        Reply::Ok => "OK",
        Reply::Retry => "RETRY",
        Reply::Reject => "REJECT",
        Reply::Hold => {
            // Drain until the consumer closes the connection (deadline or process death).
            let _ = reader.read_to_end(&mut Vec::new());
            return;
        }
    };
    let mut stream = &stream;
    if writeln!(stream, "{answer}")
        .and_then(|()| stream.flush())
        .is_ok()
        && reply == Reply::Ok
    {
        state.lock().unwrap().log[index].completed = true;
    }
}

/// The process contract both engine binaries implement, so one harness drives either.
pub mod contract {
    use std::collections::HashMap;
    use std::fmt::Display;
    use std::io::Write;
    use std::sync::Arc;
    use std::time::Duration;

    use application::{DocumentReceived, DocumentReceivedConsumer, Intake, MessageId};

    use crate::PeerConsumer;

    /// What a worker's workflows read: process configuration, never durable state.
    pub struct Deps {
        pub consumer: Arc<dyn DocumentReceivedConsumer + Send + Sync>,
        pub variant: Variant,
        pub attempts: u32,
        halt_after: Option<usize>,
        halt_after_effect: bool,
    }

    impl Deps {
        /// Fault injection: parks the Intake forever once `accepted` handoffs are durable.
        pub async fn handed_off(&self, accepted: usize, event: &DocumentReceived) {
            announce(format_args!("HANDOFF {} {}", event.position, event.id));
            if self.halt_after == Some(accepted) {
                announce(format_args!("HALT {accepted}"));
                std::future::pending::<()>().await;
            }
        }

        /// Fault injection: parks a consumer forever after its external effect, before the
        /// engine records it.
        pub async fn effect_done(&self, event: &DocumentReceived) {
            if self.halt_after_effect {
                announce(format_args!("EFFECT {}", event.id));
                std::future::pending::<()>().await;
            }
        }
    }

    /// Workflow code selected at worker start, to replay old history under changed code.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Variant {
        /// Hand off Documents in attachment order.
        V1,
        /// Hand off Documents in reverse order, without engine versioning.
        V2,
        /// V2 behind the engine's own versioning primitive, where one exists.
        V2Versioned,
    }

    /// `<command> --key value ...`; every key is required unless read with [`Args::opt`].
    pub struct Args {
        pub command: String,
        values: HashMap<String, String>,
    }

    impl Args {
        pub fn from_env() -> Result<Self, String> {
            let mut argv = std::env::args().skip(1);
            let command = argv.next().ok_or("missing command")?;
            let mut values = HashMap::new();
            while let Some(key) = argv.next() {
                let key = key
                    .strip_prefix("--")
                    .ok_or_else(|| format!("unexpected {key}"))?;
                let value = argv
                    .next()
                    .ok_or_else(|| format!("--{key} needs a value"))?;
                values.insert(key.to_owned(), value);
            }
            Ok(Self { command, values })
        }

        pub fn opt(&self, key: &str) -> Option<&str> {
            self.values.get(key).map(String::as_str)
        }

        pub fn get(&self, key: &str) -> Result<&str, String> {
            self.opt(key).ok_or_else(|| format!("missing --{key}"))
        }

        pub fn parse<T: std::str::FromStr>(&self, key: &str) -> Result<T, String> {
            self.get(key)?
                .parse()
                .map_err(|_| format!("invalid --{key}"))
        }

        pub fn intake(&self) -> Result<Intake, String> {
            let message_id =
                MessageId::parse(self.get("message-id")?).map_err(|e| e.to_string())?;
            Intake::new(message_id, self.parse("documents")?).map_err(|e| e.to_string())
        }

        pub fn variant(&self) -> Result<Variant, String> {
            match self.opt("variant").unwrap_or("v1") {
                "v1" => Ok(Variant::V1),
                "v2" => Ok(Variant::V2),
                "v2-versioned" => Ok(Variant::V2Versioned),
                other => Err(format!("unknown variant {other}")),
            }
        }

        /// The worker configuration: `--peer`, `--deadline-ms`, `--attempts`, `--variant`,
        /// optional `--halt-after <handoffs>` and `--halt-after-effect yes`.
        pub fn deps(&self) -> Result<Deps, String> {
            Ok(Deps {
                consumer: Arc::new(PeerConsumer::new(
                    self.parse("peer")?,
                    Duration::from_millis(self.parse("deadline-ms")?),
                )),
                variant: self.variant()?,
                halt_after: self
                    .opt("halt-after")
                    .map(|_| self.parse("halt-after"))
                    .transpose()?,
                attempts: self.parse("attempts")?,
                halt_after_effect: self.opt("halt-after-effect") == Some("yes"),
            })
        }
    }

    /// One line on stdout, flushed: the harness reads these markers.
    pub fn announce(line: impl Display) {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}
