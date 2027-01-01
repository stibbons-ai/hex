//! Controlled Slack Socket Mode, Slack Web API, and model peers for assistant walkthroughs.
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle, sleep};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tungstenite::{Message, WebSocket};

#[path = "slack.rs"]
pub mod slack;
use slack::{API_KEY, APP_TOKEN, BOT_TOKEN, DM, TEAM};

const SERVER: &str = env!("CARGO_BIN_EXE_hex-server");
/// Marks private content that must never reach a log; some tests store it on purpose.
pub const CANARY: &str = "CANARY-5e2a";

/// How the peer answers `assistant.threads.setStatus`.
#[derive(Clone, Copy, Default)]
pub enum Typing {
    #[default]
    Unsupported,
    Stalled,
}

/// How the peer answers `/v1/messages`.
#[derive(Clone, Copy, Default)]
pub enum Model {
    #[default]
    Answers,
    LongAnswer,
    Down,
    /// Holds each request until the test sets another mode, at most 30 s.
    Stalled,
}

/// One request the HTTP peer received.
#[derive(Debug, Clone)]
pub struct Seen {
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Value,
}

#[derive(Default)]
struct PeerState {
    seen: Vec<Seen>,
    /// Replies to the next `apps.connections.open` calls; then a usable URL.
    opens: VecDeque<Value>,
    answers: usize,
    typing: Typing,
    model: Model,
}

impl PeerState {
    fn matching(&self, path: &str) -> Vec<Seen> {
        self.seen
            .iter()
            .filter(|s| s.path == path)
            .cloned()
            .collect()
    }
}

struct Listener {
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    fn start(mut handle: impl FnMut(TcpStream) + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = thread::spawn(move || {
            for stream in listener.incoming() {
                if stopping.load(Ordering::Acquire) {
                    break;
                }
                handle(stream.unwrap());
            }
        });
        Self {
            port,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The Slack Web API and the model provider on one loopback HTTP port.
pub struct HttpPeer {
    pub port: u16,
    _listener: Listener,
    state: Arc<(Mutex<PeerState>, Condvar)>,
}

type Script = dyn Fn(&Seen) -> Option<(u16, Value)> + Send + Sync;

impl HttpPeer {
    pub fn start(ws_port: u16) -> Self {
        Self::listen(ws_port, None)
    }

    pub fn scripted(
        ws_port: u16,
        script: impl Fn(&Seen) -> Option<(u16, Value)> + Send + Sync + 'static,
    ) -> Self {
        Self::listen(ws_port, Some(Arc::new(script)))
    }

    fn listen(ws_port: u16, script: Option<Arc<Script>>) -> Self {
        let state = Arc::new((Mutex::new(PeerState::default()), Condvar::new()));
        let shared = state.clone();
        let listener = Listener::start(move |stream| {
            let state = shared.clone();
            let script = script.clone();
            thread::spawn(move || serve_http(stream, &state, ws_port, script.as_deref()));
        });
        Self {
            port: listener.port,
            _listener: listener,
            state,
        }
    }

    pub fn script_opens(&self, replies: impl IntoIterator<Item = Value>) {
        self.state.0.lock().unwrap().opens.extend(replies);
    }

    pub fn set(&self, typing: Typing, model: Model) {
        let mut state = self.state.0.lock().unwrap();
        (state.typing, state.model) = (typing, model);
        self.state.1.notify_all();
    }

    pub fn no_requests(&self) -> bool {
        self.state.0.lock().unwrap().seen.is_empty()
    }

    pub fn seen(&self, path: &str) -> Vec<Seen> {
        self.state.0.lock().unwrap().matching(path)
    }

    /// Waits up to 30 s for `count` requests to `path`, allowing 13 s of retry backoff.
    pub fn wait_for(&self, path: &str, count: usize) -> Vec<Seen> {
        self.wait_for_within(path, count, Duration::from_secs(30))
    }

    pub fn wait_for_within(&self, path: &str, count: usize, timeout: Duration) -> Vec<Seen> {
        let (lock, changed) = &*self.state;
        let deadline = Instant::now() + timeout;
        let mut state = lock.lock().unwrap();
        loop {
            let seen = state.matching(path);
            if seen.len() >= count {
                return seen;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "{path} requested {} times, not {count}",
                seen.len()
            );
            state = changed.wait_timeout(state, left).unwrap().0;
        }
    }
}

fn serve_http(
    stream: TcpStream,
    state: &(Mutex<PeerState>, Condvar),
    ws_port: u16,
    script: Option<&Script>,
) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let path = line.split(' ').nth(1).unwrap_or("").to_owned();
    let mut headers = HashMap::new();
    loop {
        line.clear();
        reader.read_line(&mut line).unwrap();
        let Some((name, value)) = line.trim_end().split_once(": ") else {
            break;
        };
        headers.insert(name.to_ascii_lowercase(), value.to_owned());
    }
    let length = headers
        .get("content-length")
        .map_or(0, |n| n.parse().unwrap());
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);

    let (lock, changed) = state;
    let seen = Seen {
        path: path.clone(),
        headers,
        body,
    };
    let scripted = script.map(|_| seen.clone());
    lock.lock().unwrap().seen.push(seen);
    changed.notify_all();
    let scripted = script
        .zip(scripted)
        .and_then(|(script, seen)| script(&seen));
    let (status, reply, stall) = if let Some((status, reply)) = scripted {
        (status, reply, false)
    } else {
        let mut state = lock.lock().unwrap();
        if path == "/v1/messages" {
            let held = Instant::now() + Duration::from_secs(30);
            while matches!(state.model, Model::Stalled) {
                let left = held.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                state = changed.wait_timeout(state, left).unwrap().0;
            }
        }
        match path.as_str() {
            "/api/apps.connections.open" => (
                200,
                state.opens.pop_front().unwrap_or_else(|| {
                    json!({"ok": true, "url": format!("ws://127.0.0.1:{ws_port}/link/?ticket=t1")})
                }),
                false,
            ),
            "/api/assistant.threads.setStatus" => match state.typing {
                Typing::Unsupported => (
                    200,
                    json!({"ok": false, "error": "method_not_supported_for_channel_type"}),
                    false,
                ),
                Typing::Stalled => (200, json!({"ok": true}), true),
            },
            "/api/chat.postMessage" => (200, json!({"ok": true, "ts": "2.000001"}), false),
            "/v1/messages" => match state.model {
                Model::Answers | Model::LongAnswer => {
                    state.answers += 1;
                    let mut text = format!("ANSWER-{} from the model: <!here> & co", state.answers);
                    if matches!(state.model, Model::LongAnswer) {
                        text.push_str(&"x".repeat(8192));
                    }
                    (
                        200,
                        json!({"content": [{"type": "text", "text": text}], "stop_reason": "end_turn"}),
                        false,
                    )
                }
                Model::Down => (
                    500,
                    json!({"error": {"message": format!("{CANARY} provider detail")}}),
                    false,
                ),
                Model::Stalled => (503, json!({}), false),
            },
            _ => (404, json!({}), false),
        }
    };
    if stall {
        // Longer than the service's typing deadline.
        sleep(Duration::from_secs(5));
    }
    let body = reply.to_string();
    let mut stream = stream;
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n{body}",
        body.len()
    );
}

/// Socket Mode: each connection the service opens, after the WebSocket handshake.
pub struct WsPeer {
    pub port: u16,
    _listener: Listener,
    accepted: std::sync::mpsc::Receiver<WebSocket<TcpStream>>,
}

impl WsPeer {
    pub fn start() -> Self {
        let (send, accepted) = std::sync::mpsc::channel();
        let listener = Listener::start(move |stream| {
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let socket = tungstenite::accept(stream).unwrap();
            let _ = send.send(socket);
        });
        Self {
            port: listener.port,
            _listener: listener,
            accepted,
        }
    }

    pub fn next(&self) -> Slack {
        let mut socket = self
            .accepted
            .recv_timeout(Duration::from_secs(15))
            .expect("the service did not connect over Socket Mode");
        socket
            .send(Message::text(json!({"type": "hello"}).to_string()))
            .unwrap();
        Slack { socket, sent: 0 }
    }
}

/// One Socket Mode connection, from Slack's side.
pub struct Slack {
    pub socket: WebSocket<TcpStream>,
    pub sent: usize,
}

impl Slack {
    /// Sends one envelope and waits for its acknowledgement.
    pub fn send(&mut self, kind: &str, payload: Value) {
        self.sent += 1;
        let id = format!("env-{}", self.sent);
        let envelope = json!({
            "envelope_id": id, "type": kind, "payload": payload,
            "accepts_response_payload": false,
        });
        self.socket
            .send(Message::text(envelope.to_string()))
            .unwrap();
        loop {
            match self.socket.read().expect("no acknowledgement") {
                Message::Text(text) => {
                    let ack: Value = serde_json::from_str(text.as_str()).unwrap();
                    assert_eq!(ack, json!({"envelope_id": id}));
                    return;
                }
                Message::Ping(_) | Message::Pong(_) => {}
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    pub fn event(&mut self, team: &str, event: Value) {
        self.send(
            "events_api",
            json!({"type": "event_callback", "team_id": team, "event": event}),
        );
    }

    pub fn dm(&mut self, user: &str, text: &str, ts: &str, thread_ts: Option<&str>) {
        let mut event = json!({
            "type": "message", "channel": DM, "channel_type": "im", "user": user,
            "text": text, "ts": ts, "event_ts": ts,
        });
        if let Some(root) = thread_ts {
            event["thread_ts"] = json!(root);
        }
        self.event(TEAM, event);
    }
}

/// An isolated service home with a private socket directory.
pub struct Home {
    pub dir: TempDir,
}

impl Default for Home {
    fn default() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("hex")
            .tempdir_in("/tmp")
            .unwrap();
        fs::create_dir(dir.path().join("run")).unwrap();
        fs::set_permissions(dir.path().join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(dir.path().join("state")).unwrap();
        fs::set_permissions(dir.path().join("state"), fs::Permissions::from_mode(0o700)).unwrap();
        Self { dir }
    }
}

impl Home {
    pub fn socket(&self) -> PathBuf {
        self.dir.path().join("run/hex.sock")
    }

    pub fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    fn log(&self) -> PathBuf {
        self.dir.path().join("stderr.log")
    }

    pub fn configure(&self, http_port: u16, edit: impl Fn(String) -> String) -> PathBuf {
        let config = format!(
            "socket = \"{}\"\nstate = \"{}\"\n{}",
            self.socket().display(),
            self.state().display(),
            slack::settings(http_port)
        );
        let path = self.dir.path().join("hex.toml");
        fs::write(&path, edit(config)).unwrap();
        path
    }

    pub fn spawn(&self, config: &Path, env: &[(&str, &str)]) -> Service {
        let mut command = Command::new(SERVER);
        command.arg("--config").arg(config);
        self.spawn_with(command, env)
    }

    pub fn spawn_with(&self, mut command: Command, env: &[(&str, &str)]) -> Service {
        let log = self.log();
        if log.exists() {
            assert_clean(&fs::read_to_string(&log).unwrap());
        }
        command
            .env_remove("HEX_SLACK_APP_TOKEN")
            .env_remove("HEX_SLACK_BOT_TOKEN")
            .env_remove("HEX_ANTHROPIC_API_KEY")
            .stdout(Stdio::null())
            .stderr(File::create(log).unwrap());
        for (name, value) in env {
            command.env(name, value);
        }
        Service(Some(command.spawn().unwrap()))
    }

    pub fn stderr(&self) -> String {
        fs::read_to_string(self.log()).unwrap()
    }
}

/// A started service, killed and reaped if a failing test leaves it running.
pub struct Service(Option<Child>);

impl Service {
    pub fn pid(&self) -> libc::pid_t {
        self.0.as_ref().unwrap().id() as libc::pid_t
    }

    pub fn kill(mut self) {
        let mut child = self.0.take().unwrap();
        child.kill().unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    }

    /// Waits for the service to exit, at most 10 s.
    pub fn exit_code(mut self) -> Option<i32> {
        let child = self.0.as_mut().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() <= deadline,
                "hex-server did not exit within 10 s"
            );
            sleep(Duration::from_millis(10));
        }
        self.0.take().unwrap().wait().unwrap().code()
    }
}

impl Service {
    pub fn terminate(&self) {
        // SAFETY: plain kill(2) on our own child's pid.
        assert_eq!(unsafe { libc::kill(self.pid(), libc::SIGTERM) }, 0);
    }

    pub fn stop(self) {
        self.terminate();
        assert_eq!(self.exit_code(), Some(0));
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub fn status(socket: &Path) -> String {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream.write_all(b"status\n").unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    reply
}

pub fn assert_clean(log: &str) {
    for secret in [
        CANARY,
        APP_TOKEN,
        BOT_TOKEN,
        API_KEY,
        "QUESTION-",
        "ANSWER-",
        "ticket",
    ] {
        assert!(!log.contains(secret), "{secret} leaked: {log}");
    }
}
