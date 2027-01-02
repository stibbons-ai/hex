//! Scripted TLS SMTP peer for both production walkthroughs and adapter contracts.

use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use hex_adapters::mime::MimeEmail;
use hex_application::ReadEmail;
use rustls::{ServerConnection, StreamOwned};

use super::{BOUND, server_tls};

/// The user and password a target must log in with.
pub(super) type Login = (&'static str, &'static str);
pub(super) const SEV_LOGIN: Login = ("sevdesk-user", "SENTINEL-sevdesk-pass");
pub(super) const PAPER_LOGIN: Login = ("paperless-user", "SENTINEL-paperless-pass");

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Stage {
    Greeting,
    Ehlo,
    Auth,
    /// The credentials arrived after the AUTH challenge.
    Password,
    Mail,
    Rcpt,
    Data,
    Body,
    End,
    Quit,
    Closed,
}

#[derive(Clone, Copy)]
pub(super) enum Action {
    Normal,
    Reply(&'static str),
    ReplyAndExpectClose(&'static str),
    DuringBody(&'static str),
    Close,
    Hold,
}

#[derive(Debug)]
pub(super) struct Submission {
    pub from: String,
    pub to: String,
    pub message: Vec<u8>,
}

pub(super) struct SmtpPeer {
    pub port: u16,
    pub submissions: Receiver<Submission>,
    pub stages: Receiver<(usize, Stage)>,
    connections: Arc<AtomicUsize>,
    stop: Arc<(Mutex<bool>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl SmtpPeer {
    pub fn start(script: impl Fn(usize, Stage) -> Action + Send + Sync + 'static) -> Self {
        Self::start_as("server.pem", SEV_LOGIN, script)
    }

    pub fn start_as(
        leaf: &str,
        login: Login,
        script: impl Fn(usize, Stage) -> Action + Send + Sync + 'static,
    ) -> Self {
        let tls = server_tls(leaf);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (send, submissions) = mpsc::channel();
        let (stage, stages) = mpsc::channel();
        let connections = Arc::new(AtomicUsize::new(0));
        let count = connections.clone();
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let shutdown = stop.clone();
        let script = Arc::new(script);
        let worker = thread::spawn(move || {
            let mut sessions = Vec::new();
            for socket in listener.incoming() {
                if *shutdown.0.lock().unwrap() {
                    break;
                }
                let socket = socket.unwrap();
                socket.set_read_timeout(Some(BOUND)).unwrap();
                socket.set_write_timeout(Some(BOUND)).unwrap();
                let i = count.fetch_add(1, Ordering::Relaxed);
                let tls = ServerConnection::new(tls.clone()).unwrap();
                let mut wire = BufReader::new(StreamOwned::new(tls, socket));
                let (script, send, stage, shutdown) = (
                    script.clone(),
                    send.clone(),
                    stage.clone(),
                    shutdown.clone(),
                );
                sessions.push(thread::spawn(move || {
                    let script = |at| script(i, at);
                    let stage = |at| {
                        let _ = stage.send((i, at));
                    };
                    let hold = || {
                        let (lock, wake) = &*shutdown;
                        let _ = wake
                            .wait_timeout_while(lock.lock().unwrap(), BOUND, |stopped| !*stopped)
                            .unwrap();
                    };
                    let _ = dialog(&mut wire, login, &script, &stage, &hold, &send);
                    stage(Stage::Closed);
                }));
            }
            // Never let an assertion look like an ordinary disconnect to the test.
            assert!(
                sessions
                    .into_iter()
                    .map(JoinHandle::join)
                    .all(|end| end.is_ok())
            );
        });
        Self {
            port,
            submissions,
            stages,
            connections,
            stop,
            worker: Some(worker),
        }
    }

    pub fn count(&self) -> usize {
        self.connections.load(Ordering::Relaxed)
    }

    pub fn next(&self) -> Submission {
        self.submissions
            .recv_timeout(BOUND)
            .expect("SMTP submission")
    }

    pub fn reached(&self, wanted: Stage) {
        loop {
            let (_, stage) = self.stages.recv_timeout(BOUND).expect("SMTP stage");
            if stage == wanted {
                return;
            }
        }
    }
}

impl Drop for SmtpPeer {
    fn drop(&mut self) {
        *self.stop.0.lock().unwrap() = true;
        self.stop.1.notify_all();
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        let worker = self.worker.take().unwrap().join();
        assert!(
            thread::panicking() || worker.is_ok(),
            "the client broke the SMTP peer's expectations, see above"
        );
    }
}

type Wire = BufReader<StreamOwned<ServerConnection, TcpStream>>;

fn dialog(
    wire: &mut Wire,
    login: Login,
    script: &dyn Fn(Stage) -> Action,
    reached: &dyn Fn(Stage),
    hold: &dyn Fn(),
    capture: &Sender<Submission>,
) -> io::Result<()> {
    let answer = |wire: &mut Wire, at, normal: &str| {
        reached(at);
        let (reply, proceed) = match script(at) {
            Action::Normal => (normal, true),
            Action::Reply(text) => (text, false),
            Action::ReplyAndExpectClose(text) => {
                write_reply(wire, text)?;
                match wire.fill_buf() {
                    Ok(bytes) => assert!(bytes.is_empty(), "SMTP client sent bytes after refusal"),
                    Err(error) => assert!(
                        matches!(
                            error.kind(),
                            io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
                        ),
                        "expected client disconnect: {error}"
                    ),
                }
                return Ok(false);
            }
            Action::DuringBody(_) => unreachable!("only valid during DATA transfer"),
            Action::Close => return Ok(false),
            Action::Hold => {
                hold();
                return Ok(false);
            }
        };
        write_reply(wire, reply).map(|()| proceed)
    };
    if !answer(wire, Stage::Greeting, "220 loopback ready\r\n")? {
        return Ok(());
    }
    assert_eq!(command(wire)?, "EHLO [127.0.0.1]");
    if !answer(wire, Stage::Ehlo, "250-loopback\r\n250 AUTH PLAIN\r\n")? {
        return Ok(());
    }
    let auth = command(wire)?;
    assert!(auth.len() <= 510);
    assert!(auth == "AUTH PLAIN" || auth.starts_with("AUTH PLAIN "));
    if auth == "AUTH PLAIN" {
        if !answer(wire, Stage::Auth, "334 \r\n")? {
            return Ok(());
        }
        assert_login(&command(wire)?, login);
        if !answer(wire, Stage::Password, "235 accepted\r\n")? {
            return Ok(());
        }
    } else {
        assert_login(&auth["AUTH PLAIN ".len()..], login);
        if !answer(wire, Stage::Auth, "235 accepted\r\n")? {
            return Ok(());
        }
    }
    let from = command(wire)?;
    if !answer(wire, Stage::Mail, "250 sender OK\r\n")? {
        return Ok(());
    }
    let to = command(wire)?;
    if !answer(wire, Stage::Rcpt, "250 recipient OK\r\n")? {
        return Ok(());
    }
    assert_eq!(command(wire)?, "DATA");
    if !answer(wire, Stage::Data, "354 continue\r\n")? {
        return Ok(());
    }
    reached(Stage::Body);
    let mut during_body = None;
    match script(Stage::Body) {
        Action::Normal => {}
        Action::DuringBody(text) => during_body = Some(text),
        Action::Close => return Ok(()),
        Action::Hold => {
            hold();
            return Ok(());
        }
        Action::Reply(text) => {
            write_reply(wire, text)?;
            return Ok(());
        }
        Action::ReplyAndExpectClose(_) => unreachable!("only valid at a reply stage"),
    }
    let mut message = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        if wire.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        if line == b".\r\n" {
            break;
        }
        assert!(line.len() <= 1000 && line.ends_with(b"\r\n"));
        assert!(
            !line.starts_with(b"."),
            "test data must not start with a dot"
        );
        if let Some(text) = during_body.take() {
            write_reply(wire, text)?;
        }
        message.extend_from_slice(&line);
    }
    let _ = capture.send(Submission { from, to, message });
    if answer(wire, Stage::End, "250 queued\r\n")? && command(wire)? == "QUIT" {
        answer(wire, Stage::Quit, "221 bye\r\n")?;
    }
    Ok(())
}

/// Decodes the payload with the independent mail parser; never prints it.
fn assert_login(payload: &str, (user, password): Login) {
    let mail = format!(
        "Content-Type: application/pdf\r\nContent-Transfer-Encoding: base64\r\n\r\n{payload}\r\n"
    );
    let reader = MimeEmail::default();
    let parts = reader.parts(mail.as_bytes()).unwrap();
    let expected = format!("\0{user}\0{password}");
    assert!(
        parts.len() == 1 && *parts[0].bytes == *expected.as_bytes(),
        "wrong SMTP credentials"
    );
}

fn command(wire: &mut Wire) -> io::Result<String> {
    let mut line = String::new();
    if wire.read_line(&mut line)? == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    assert!(line.ends_with("\r\n"));
    line.truncate(line.len() - 2);
    Ok(line)
}

fn write_reply(wire: &mut Wire, text: &str) -> io::Result<()> {
    wire.get_mut().write_all(text.as_bytes())?;
    wire.get_mut().flush()
}
