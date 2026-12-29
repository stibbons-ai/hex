//! Slack assistant walkthrough over real processes: the built `hex-server` against controlled
//! peers on loopback. One HTTP peer plays the Slack Web API and the Anthropic Messages API;
//! one WebSocket peer plays Socket Mode. No credentials or traffic leave the machine; every
//! token, question and answer is a sentinel the test looks for afterwards.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use hex_adapters::conversations::SqliteConversationStore;
use hex_adapters::slack::ADAPTER;
use hex_application::{ChatRequest, ConversationStore, LedgerError};
use hex_domain::{ChatId, Conversation, MessageText, MessageTs};
use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::TempDir;
use tungstenite::{Message, WebSocket};

#[path = "support/slack.rs"]
mod slack;
use slack::{API_KEY, APP_TOKEN, BOT_TOKEN, DM, MODEL, TEAM, TOKENS, USER};

const SERVER: &str = env!("CARGO_BIN_EXE_hex-server");
/// Marks every message the service must never read, store, log or answer.
const CANARY: &str = "CANARY-5e2a";
const FAILURE_REPLY: &str =
    "Sorry, I could not answer that just now. Please try again in a moment.";

/// How the peer answers `assistant.threads.setStatus` and `/v1/messages`.
#[derive(Clone, Copy, Default)]
enum Typing {
    #[default]
    Unsupported,
    Stalled,
}

#[derive(Clone, Copy, Default)]
enum Model {
    #[default]
    Answers,
    LongAnswer,
    Down,
    /// Holds each request until the test sets another mode, at most 30 s.
    Stalled,
}

/// One request the HTTP peer received.
#[derive(Debug, Clone)]
struct Seen {
    path: String,
    headers: HashMap<String, String>,
    body: Value,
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

/// The Slack Web API and the model provider on one loopback HTTP port.
struct HttpPeer {
    port: u16,
    state: Arc<(Mutex<PeerState>, Condvar)>,
}

impl HttpPeer {
    fn start(ws_port: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new((Mutex::new(PeerState::default()), Condvar::new()));
        let shared = state.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let state = shared.clone();
                thread::spawn(move || serve_http(stream.unwrap(), &state, ws_port));
            }
        });
        Self { port, state }
    }

    fn script_opens(&self, replies: impl IntoIterator<Item = Value>) {
        self.state.0.lock().unwrap().opens.extend(replies);
    }

    fn set(&self, typing: Typing, model: Model) {
        let mut state = self.state.0.lock().unwrap();
        (state.typing, state.model) = (typing, model);
        self.state.1.notify_all();
    }

    fn seen(&self, path: &str) -> Vec<Seen> {
        self.state.0.lock().unwrap().matching(path)
    }

    /// Waits until `path` was requested `count` times, at most 15 s.
    fn wait_for(&self, path: &str, count: usize) -> Vec<Seen> {
        let (lock, changed) = &*self.state;
        let deadline = Instant::now() + Duration::from_secs(15);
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

fn serve_http(stream: TcpStream, state: &(Mutex<PeerState>, Condvar), ws_port: u16) {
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
    let (status, reply, stall) = {
        let mut state = lock.lock().unwrap();
        state.seen.push(Seen {
            path: path.clone(),
            headers,
            body,
        });
        changed.notify_all();
        if path == "/v1/messages" {
            let held = Instant::now() + Duration::from_secs(30);
            while matches!(state.model, Model::Stalled) && Instant::now() < held {
                state = changed
                    .wait_timeout(state, Duration::from_millis(100))
                    .unwrap()
                    .0;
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
struct WsPeer {
    port: u16,
    accepted: std::sync::mpsc::Receiver<WebSocket<TcpStream>>,
}

impl WsPeer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (send, accepted) = std::sync::mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let socket = tungstenite::accept(stream).unwrap();
                if send.send(socket).is_err() {
                    return;
                }
            }
        });
        Self { port, accepted }
    }

    fn next(&self) -> Slack {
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
struct Slack {
    socket: WebSocket<TcpStream>,
    sent: usize,
}

impl Slack {
    /// Sends one envelope and waits for its acknowledgement.
    fn send(&mut self, kind: &str, payload: Value) {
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

    fn event(&mut self, team: &str, event: Value) {
        self.send(
            "events_api",
            json!({"type": "event_callback", "team_id": team, "event": event}),
        );
    }

    fn dm(&mut self, user: &str, text: &str, ts: &str, thread_ts: Option<&str>) {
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
struct Home {
    dir: TempDir,
}

impl Home {
    fn new() -> Self {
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

    fn socket(&self) -> PathBuf {
        self.dir.path().join("run/hex.sock")
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    fn log(&self) -> PathBuf {
        self.dir.path().join("stderr.log")
    }

    fn configure(&self, http_port: u16, edit: impl Fn(String) -> String) -> PathBuf {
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

    fn spawn(&self, config: &Path, env: &[(&str, &str)]) -> Service {
        let mut command = Command::new(SERVER);
        command
            .arg("--config")
            .arg(config)
            .env_remove("HEX_SLACK_APP_TOKEN")
            .env_remove("HEX_SLACK_BOT_TOKEN")
            .env_remove("HEX_ANTHROPIC_API_KEY")
            .stdout(Stdio::null())
            .stderr(File::create(self.log()).unwrap());
        for (name, value) in env {
            command.env(name, value);
        }
        Service(Some(command.spawn().unwrap()))
    }

    fn stderr(&self) -> String {
        fs::read_to_string(self.log()).unwrap()
    }
}

/// A started service, killed and reaped if a failing test leaves it running.
struct Service(Option<Child>);

impl Service {
    fn pid(&self) -> libc::pid_t {
        self.0.as_ref().unwrap().id() as libc::pid_t
    }

    fn kill(mut self) {
        let mut child = self.0.take().unwrap();
        child.kill().unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    }

    /// Waits for the service to exit, at most 10 s.
    fn exit_code(mut self) -> Option<i32> {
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

impl Drop for Service {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn status(socket: &Path) -> String {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream.write_all(b"status\n").unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    reply
}

fn assert_clean(log: &str) {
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

/// The example's commented assistant block, once uncommented, passes validation and the
/// credential and state checks; the service then stops at the test socket's missing directory.
#[test]
fn the_example_assistant_settings_are_valid() {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/hex.example.toml");
    let example = fs::read_to_string(example).unwrap();
    let (head, block) = example.split_at(example.find("# [slack]").unwrap());
    let block: String = block
        .lines()
        .map(|line| format!("{}\n", line.trim_start_matches('#').trim_start()))
        .collect();
    let home = Home::new();
    let config = home.dir.path().join("example.toml");
    let head = head
        .replace(
            "# state = \"/Users/you/.local/state/hex\"",
            &format!("state = \"{}\"", home.state().display()),
        )
        .replace(
            "socket = \"/Users/you/.local/state/hex/hex.sock\"",
            &format!(
                "socket = \"{}/missing/hex.sock\"",
                home.dir.path().display()
            ),
        );
    fs::write(&config, format!("{head}{block}")).unwrap();
    assert_eq!(home.spawn(&config, &TOKENS).exit_code(), Some(1));
    let log = home.stderr();
    assert!(log.contains("its directory does not exist"), "{log}");
}

/// A test that fails while the service runs leaves no process behind.
#[test]
fn a_dropped_service_is_killed_and_reaped() {
    let peer = HttpPeer::start(1);
    let home = Home::new();
    let service = home.spawn(&home.configure(peer.port, |c| c), &TOKENS);
    peer.wait_for("/api/apps.connections.open", 1);
    let pid = service.pid();
    drop(service);
    // SAFETY: kill(2) with signal 0 only asks whether the pid exists; a zombie still would.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

/// A settings edit, the credentials in the environment, and the expected diagnostic.
type Case = (
    fn(String) -> String,
    &'static [(&'static str, &'static str)],
    &'static str,
);

/// Unusable assistant settings or credentials stop the service before it serves or calls
/// anything, naming only the setting or variable.
#[test]
fn unusable_assistant_settings_fail_closed() {
    let peer = HttpPeer::start(1);
    let cases: [Case; 5] = [
        (
            |c| c.replace(&format!("[\"{USER}\"]"), "[]"),
            &TOKENS,
            "setting `slack.allowed_users` must list exactly one",
        ),
        (
            |c| c.replace(&format!("allowed_users = [\"{USER}\"]\n"), ""),
            &TOKENS,
            "missing setting `slack.allowed_users`",
        ),
        (
            |c| c.replace(&format!("\"{DM}\""), "\"C0PUBLIC\""),
            &TOKENS,
            "setting `slack.main_channel` must be the Slack ID of a direct message",
        ),
        (|c| c, &TOKENS[1..], "HEX_SLACK_APP_TOKEN is not set"),
        (
            |c| c,
            &[
                ("HEX_SLACK_APP_TOKEN", BOT_TOKEN),
                ("HEX_SLACK_BOT_TOKEN", BOT_TOKEN),
                ("HEX_ANTHROPIC_API_KEY", API_KEY),
            ],
            "HEX_SLACK_APP_TOKEN must be a token starting with `xapp-`",
        ),
    ];
    for (edit, env, want) in cases {
        let home = Home::new();
        let config = home.configure(peer.port, edit);
        assert_eq!(home.spawn(&config, env).exit_code(), Some(1));
        let log = home.stderr();
        assert!(log.contains(want), "{want}: {log}");
        assert_clean(&log);
        assert!(!home.socket().exists());
    }
    assert!(
        peer.state.0.lock().unwrap().seen.is_empty(),
        "a peer was called"
    );
}

/// While the model is busy, every envelope is still acknowledged at once (`Slack::send` waits
/// at most 10 s for each). Past 16 waiting requests, further ones are dropped and logged; the
/// rest are answered once each, in their own threads. A dropped request is new on redelivery
/// after restart, with no history from the dropped delivery.
#[test]
fn a_busy_model_never_holds_acknowledgements_and_overflow_is_dropped() {
    let ws = WsPeer::start();
    let peer = HttpPeer::start(ws.port);
    let home = Home::new();
    let config = home.configure(peer.port, |c| c);
    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    peer.set(Typing::Unsupported, Model::Stalled);
    let ts = |n: usize| format!("{}.000100", 600 + n);

    slack.dm(USER, "QUESTION-0 in flight", &ts(0), None);
    peer.wait_for("/v1/messages", 1);
    for n in 1..=16 {
        slack.dm(USER, &format!("QUESTION-{n} waiting"), &ts(n), None);
    }
    // Two over the limit: the second is acknowledged only if the first's drop did not block.
    for n in 17..=18 {
        slack.dm(USER, &format!("QUESTION-{n} overflow"), &ts(n), None);
    }

    peer.set(Typing::Unsupported, Model::Answers);
    peer.wait_for("/api/chat.postMessage", 17);
    // SAFETY: plain kill(2) on our own child's pid.
    assert_eq!(unsafe { libc::kill(service.pid(), libc::SIGTERM) }, 0);
    assert_eq!(service.exit_code(), Some(0));

    let asked = peer.seen("/v1/messages");
    assert_eq!(asked.len(), 17);
    assert!(
        asked
            .iter()
            .all(|a| !a.body.to_string().contains("overflow")),
        "a dropped request reached the model"
    );
    let mut answered: Vec<String> = peer
        .seen("/api/chat.postMessage")
        .iter()
        .map(|p| p.body["thread_ts"].as_str().unwrap().to_owned())
        .collect();
    answered.sort();
    assert_eq!(answered, (0..=16).map(ts).collect::<Vec<_>>());

    let log = home.stderr();
    assert_clean(&log);
    assert_eq!(
        log.matches("assistant: request dropped: 16 already waiting")
            .count(),
        2,
        "{log}"
    );
    assert_eq!(log.matches("reply posted").count(), 17, "{log}");

    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    let text = "QUESTION-17 redelivered";
    slack.dm(USER, text, &ts(17), None);
    let posts = peer.wait_for("/api/chat.postMessage", 18);
    assert_eq!(posts.len(), 18);
    assert_eq!(posts[17].body["thread_ts"], ts(17));
    let asked = peer.seen("/v1/messages");
    assert_eq!(asked.len(), 18);
    assert_eq!(
        asked[17].body["messages"],
        json!([{"role": "user", "content": text}])
    );

    // SAFETY: plain kill(2) on our own child's pid.
    assert_eq!(unsafe { libc::kill(service.pid(), libc::SIGTERM) }, 0);
    assert_eq!(service.exit_code(), Some(0));
    assert_eq!(peer.seen("/v1/messages").len(), 18);
    assert_eq!(peer.seen("/api/chat.postMessage").len(), 18);
    let log = home.stderr();
    assert_clean(&log);
    assert!(!log.contains("duplicate message ignored"), "{log}");
}

/// SIGTERM ends the wait between refused connection attempts at once, not after the backoff.
#[test]
fn shutdown_interrupts_the_reconnect_backoff() {
    let peer = HttpPeer::start(1);
    // A code Slack does not define is logged as unknown, never echoed.
    let mut opens = vec![json!({"ok": false, "error": "private_message_canary"})];
    opens.extend(vec![json!({"ok": false, "error": "invalid_auth"}); 9]);
    peer.script_opens(opens);
    let home = Home::new();
    let service = home.spawn(&home.configure(peer.port, |c| c), &TOKENS);
    // After the third refusal the service waits 4 s before the next attempt.
    peer.wait_for("/api/apps.connections.open", 3);
    sleep(Duration::from_millis(200));
    // SAFETY: plain kill(2) on our own child's pid.
    assert_eq!(unsafe { libc::kill(service.pid(), libc::SIGTERM) }, 0);
    let signalled = Instant::now();
    assert_eq!(service.exit_code(), Some(0));
    assert!(
        signalled.elapsed() < Duration::from_secs(1),
        "{:?}",
        signalled.elapsed()
    );
    assert_eq!(peer.seen("/api/apps.connections.open").len(), 3);
    let log = home.stderr();
    assert_clean(&log);
    assert!(!log.contains("canary"), "{log}");
    assert_eq!(
        log.matches("connection failed: apps.connections.open: channel refused the call: unknown")
            .count(),
        1,
        "{log}"
    );
    assert_eq!(
        log.matches(
            "connection failed: apps.connections.open: channel refused the call: invalid_auth"
        )
        .count(),
        2,
        "{log}"
    );
    assert!(log.ends_with("hex-server: stopped\n"), "{log}");
}

#[test]
fn only_the_allowed_user_gets_one_answer_in_the_originating_thread() {
    let ws = WsPeer::start();
    let peer = HttpPeer::start(ws.port);
    let home = Home::new();
    let config = home.configure(peer.port, |c| c);
    // Slack first refuses the app token, then hands out a URL hex must not use.
    peer.script_opens([
        json!({"ok": false, "error": "invalid_auth"}),
        json!({"ok": true, "url": "ws://10.0.0.1/link/?ticket=t0"}),
    ]);
    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();

    let opened = peer.seen("/api/apps.connections.open");
    assert_eq!(opened.len(), 3);
    assert!(
        opened
            .iter()
            .all(|o| o.headers["authorization"] == format!("Bearer {APP_TOKEN}"))
    );

    // Everything here is acknowledged and dropped before content is read or logged.
    let dm = |user: &str| {
        json!({"type": "message", "channel": DM, "channel_type": "im", "user": user,
               "text": format!("{CANARY} please answer"), "ts": "100.000001"})
    };
    let with = |mut event: Value, key: &str, value: Value| {
        event[key] = value;
        event
    };
    slack.event(TEAM, dm("U0STRANGER"));
    slack.event(TEAM, with(dm(USER), "user", Value::Null));
    // The allowed user, in a direct message that is not the configured one.
    slack.event(TEAM, with(dm(USER), "channel", json!("D0ELSEWHERE")));
    slack.event(
        TEAM,
        with(
            with(dm(USER), "channel", json!("C0PUBLIC")),
            "channel_type",
            json!("channel"),
        ),
    );
    slack.event(
        TEAM,
        with(
            with(dm(USER), "channel", json!("G0GROUP")),
            "channel_type",
            json!("mpim"),
        ),
    );
    slack.event(TEAM, with(dm(USER), "bot_id", json!("B0HEX")));
    slack.event(TEAM, with(dm(USER), "subtype", json!("bot_message")));
    slack.event(TEAM, with(dm(USER), "subtype", json!("message_changed")));
    slack.event("T0OTHER", dm(USER));
    slack.event(TEAM, with(dm(USER), "type", json!("app_mention")));
    slack.send(
        "slash_commands",
        json!({"team_id": TEAM, "user_id": USER, "text": CANARY}),
    );

    // The allowed root message, with typing unsupported by the channel.
    slack.dm(
        USER,
        "QUESTION-1 is a &lt; b &amp;&amp; c?",
        "200.000100",
        None,
    );
    let posts = peer.wait_for("/api/chat.postMessage", 1);
    let asked = peer.seen("/v1/messages");
    assert_eq!(asked.len(), 1, "the model saw a denied message");
    assert_eq!(asked[0].headers["x-api-key"], API_KEY);
    assert_eq!(asked[0].headers["anthropic-version"], "2026-10-21");
    assert_eq!(
        asked[0].body,
        json!({"model": MODEL, "max_tokens": 256,
               "messages": [{"role": "user", "content": "QUESTION-1 is a < b && c?"}]})
    );
    let typing = peer.seen("/api/assistant.threads.setStatus");
    assert_eq!(typing.len(), 1);
    assert_eq!(
        typing[0].headers["authorization"],
        format!("Bearer {BOT_TOKEN}")
    );
    assert_eq!(
        (&typing[0].body["channel_id"], &typing[0].body["thread_ts"]),
        (&json!(DM), &json!("200.000100"))
    );
    assert_eq!(
        posts[0].headers["authorization"],
        format!("Bearer {BOT_TOKEN}")
    );
    assert_eq!(
        posts[0].body,
        json!({"channel": DM, "thread_ts": "200.000100", "text": "ANSWER-1 from the model: &lt;!here&gt; &amp; co"})
    );

    // A reply in that thread, while the typing indication stalls past its deadline.
    peer.set(Typing::Stalled, Model::Answers);
    slack.dm(
        USER,
        "QUESTION-2 and next month?",
        "200.000300",
        Some("200.000100"),
    );
    let posts = peer.wait_for("/api/chat.postMessage", 2);
    assert_eq!(
        posts[1].body,
        json!({"channel": DM, "thread_ts": "200.000100", "text": "ANSWER-2 from the model: &lt;!here&gt; &amp; co"})
    );

    let asked = peer.seen("/v1/messages");
    assert_eq!(
        asked[1].body,
        json!({"model": MODEL, "max_tokens": 256, "messages": [
            {"role": "user", "content": "QUESTION-1 is a < b && c?"},
            {"role": "assistant", "content": "ANSWER-1 from the model: <!here> & co"},
            {"role": "user", "content": "QUESTION-2 and next month?"},
        ]})
    );

    // A failing model is explained once in its own thread, with nothing from the provider.
    peer.set(Typing::Unsupported, Model::Down);
    slack.dm(USER, "QUESTION-3 hello?", "300.000100", None);
    let posts = peer.wait_for("/api/chat.postMessage", 3);
    assert_eq!(
        posts[2].body,
        json!({"channel": DM, "thread_ts": "300.000100", "text": FAILURE_REPLY})
    );

    assert_eq!(
        peer.seen("/v1/messages")[2].body["messages"],
        json!([{"role": "user", "content": "QUESTION-3 hello?"}])
    );

    // Denied traffic after answers still has no effect; the local control socket still works.
    slack.event(TEAM, dm("U0STRANGER"));
    assert!(status(&home.socket()).starts_with("status running"));

    // Slack asks to reconnect: the service opens a new connection and keeps answering.
    peer.set(Typing::Unsupported, Model::Answers);
    slack.send("disconnect", Value::Null);
    let mut slack = ws.next();
    assert_eq!(peer.seen("/api/apps.connections.open").len(), 4);
    // An envelope that is not JSON is ignored without an acknowledgement.
    slack
        .socket
        .send(Message::text(format!("{CANARY} not an envelope")))
        .unwrap();
    slack.dm(USER, "QUESTION-4 still there?", "400.000100", None);
    let posts = peer.wait_for("/api/chat.postMessage", 4);
    assert_eq!(
        posts[3].body,
        json!({"channel": DM, "thread_ts": "400.000100", "text": "ANSWER-3 from the model: &lt;!here&gt; &amp; co"})
    );

    // Slack closes the connection: the service opens a new one and keeps answering.
    slack.socket.close(None).unwrap();
    let mut slack = ws.next();
    assert_eq!(peer.seen("/api/apps.connections.open").len(), 5);
    slack.dm(USER, "QUESTION-5 and now?", "500.000100", None);
    let posts = peer.wait_for("/api/chat.postMessage", 5);
    assert_eq!(
        posts[4].body,
        json!({"channel": DM, "thread_ts": "500.000100", "text": "ANSWER-4 from the model: &lt;!here&gt; &amp; co"})
    );

    // SIGTERM stops the service promptly.
    // SAFETY: plain kill(2) on our own child's pid.
    assert_eq!(unsafe { libc::kill(service.pid(), libc::SIGTERM) }, 0);
    let signalled = Instant::now();
    assert_eq!(service.exit_code(), Some(0));
    assert!(
        signalled.elapsed() < Duration::from_secs(5),
        "{:?}",
        signalled.elapsed()
    );

    // Exactly one model call and one post per admitted message; no post quotes a canary.
    assert_eq!(peer.seen("/v1/messages").len(), 5);
    assert_eq!(peer.seen("/api/assistant.threads.setStatus").len(), 5);
    let posts = peer.seen("/api/chat.postMessage");
    assert_eq!(posts.len(), 5);
    assert!(
        posts
            .iter()
            .chain(&peer.seen("/api/assistant.threads.setStatus"))
            .all(|p| {
                [&p.body["channel"], &p.body["channel_id"]]
                    .iter()
                    .all(|c| c.is_null() || **c == json!(DM))
            }),
        "an effect reached another direct message"
    );
    assert!(posts.iter().all(|p| !p.body.to_string().contains(CANARY)));

    let log = home.stderr();
    assert_clean(&log);
    for line in [
        "event ignored: sender not allowed",
        "event ignored: not in a direct message",
        "event ignored: not in the configured direct message",
        "event ignored: from a bot or app",
        "event ignored: an edit, deletion or system message",
        "event ignored: from another workspace",
        "event ignored: not a message event",
        "envelope ignored: not an Events API event",
        "typing indication failed: channel refused the call: method_not_supported_for_channel_type",
        "typing indication failed: channel call timed out",
        "no answer: model provider unavailable (HTTP 500)",
        "connection failed: apps.connections.open: channel refused the call: invalid_auth",
        "connection failed: apps.connections.open: unusable URL",
        "unreadable envelope ignored",
        "reconnecting: Slack asked to reconnect",
        "reconnecting: Slack closed the connection",
        "reply posted",
    ] {
        assert!(log.contains(line), "{line}: {log}");
    }
    assert_eq!(
        log.matches("event ignored: sender not allowed").count(),
        3,
        "{log}"
    );
    assert!(log.ends_with("hex-server: stopped\n"), "{log}");
    for entry in fs::read_dir(home.state()).unwrap() {
        let bytes = fs::read(entry.unwrap().path()).unwrap();
        assert!(
            !bytes
                .windows(CANARY.len())
                .any(|window| window == CANARY.as_bytes())
        );
    }
}

#[test]
fn slack_requires_private_state_before_listening() {
    let peer = HttpPeer::start(1);
    let home = Home::new();
    let config = home.configure(peer.port, |c| {
        c.lines()
            .filter(|line| !line.starts_with("state ="))
            .collect::<Vec<_>>()
            .join("\n")
    });
    assert_eq!(home.spawn(&config, &TOKENS).exit_code(), Some(1));
    let log = home.stderr();
    assert!(log.contains("missing setting `state`"), "{log}");
    assert!(!home.socket().exists(), "{log}");

    fs::set_permissions(home.state(), fs::Permissions::from_mode(0o750)).unwrap();
    let config = home.configure(peer.port, |c| c);
    assert_eq!(home.spawn(&config, &TOKENS).exit_code(), Some(1));
    let log = home.stderr();
    assert!(
        log.contains("use the state directory (it must be yours, mode 700)"),
        "{log}"
    );
    assert!(!home.socket().exists(), "{log}");
    assert!(peer.seen("/api/apps.connections.open").is_empty());
}

#[test]
fn an_unusable_conversation_store_is_reported_before_an_occupied_control_socket() {
    let peer = HttpPeer::start(1);
    let home = Home::new();
    let config = home.configure(peer.port, |c| c);
    let _listener = UnixListener::bind(home.socket()).unwrap();
    drop(SqliteConversationStore::open(&home.state()).unwrap());
    let set_version = |version| {
        let db = Connection::open(home.state().join("conversations.sqlite")).unwrap();
        db.pragma_update(None, "user_version", version).unwrap();
    };
    let schema_error = "stored schema version 42 is not supported (this build reads 1)";
    let socket_error = "hex-server: control socket";

    set_version(42);
    assert_eq!(home.spawn(&config, &TOKENS).exit_code(), Some(1));
    let log = home.stderr();
    assert!(log.contains(schema_error), "{log}");
    assert!(!log.contains(socket_error), "{log}");
    assert!(!log.contains("connecting over Socket Mode"), "{log}");
    assert!(peer.seen("/api/apps.connections.open").is_empty());

    set_version(1);
    assert_eq!(home.spawn(&config, &TOKENS).exit_code(), Some(1));
    let log = home.stderr();
    assert!(
        log.contains(socket_error) && log.contains("refusing to replace it"),
        "{log}"
    );
    assert!(!log.contains(schema_error), "{log}");
    assert!(peer.seen("/api/apps.connections.open").is_empty());
}

#[test]
fn the_mailbox_ca_file_cannot_release_the_live_conversation_store_lock() {
    let ws = WsPeer::start();
    let peer = HttpPeer::start(ws.port);
    let home = Home::new();
    let state = home.state();
    let pem = include_str!("fixtures/tls/ca.pem");
    let ts = MessageTs::parse("1.1").unwrap();
    let request = ChatRequest {
        conversation: Conversation {
            adapter: ADAPTER,
            workspace: ChatId::parse(TEAM).unwrap(),
            channel: ChatId::parse(DM).unwrap(),
            root: ts.clone(),
        },
        ts,
        text: MessageText::parse(&format!("\n{pem}\n")).unwrap(),
    };
    SqliteConversationStore::open(&state)
        .unwrap()
        .take(&request)
        .unwrap()
        .unwrap();

    let password = home.dir.path().join("password");
    fs::write(&password, "test-password\n").unwrap();
    fs::set_permissions(&password, fs::Permissions::from_mode(0o600)).unwrap();
    let mailbox = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = mailbox.local_addr().unwrap().port();
    let ca = state.join("conversations.sqlite");
    let config = home.configure(peer.port, |c| {
        format!(
            "{c}\n[mailbox]\nhost = \"127.0.0.1\"\nport = {port}\nuser = \"test\"\n\
             password_file = \"{}\"\nca_file = \"{}\"\ncategory = \"ER\"\n",
            password.display(),
            ca.display(),
        )
    });
    let _service = home.spawn(&config, &TOKENS);
    let _slack = ws.next();
    assert!(status(&home.socket()).starts_with("status running"));

    let error = SqliteConversationStore::open(&state).err();
    assert!(status(&home.socket()).starts_with("status running"));
    assert!(matches!(error, Some(LedgerError::InUse)), "{error:?}");
}

#[test]
fn history_and_deduplication_survive_sigkill_and_stay_scoped_to_workspace_and_channel() {
    let ws = WsPeer::start();
    let peer = HttpPeer::start(ws.port);
    let home = Home::new();
    let config = home.configure(peer.port, |c| c);
    let root = "200.000100";

    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    slack.dm(USER, "QUESTION-1 original", root, None);
    peer.wait_for("/api/chat.postMessage", 1);
    service.kill();

    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    slack.dm(USER, "QUESTION-1 original", root, None);
    slack.sent -= 1; // Redeliver the exact same envelope.
    slack.dm(USER, "QUESTION-1 original", root, None);
    slack.event(
        TEAM,
        json!({
            "type": "message", "subtype": "message_changed", "channel": DM, "channel_type": "im",
            "message": {"user": USER, "ts": root, "text": format!("{CANARY} edited")}
        }),
    );
    slack.dm(
        USER,
        &format!("{CANARY} replacement"),
        root,
        Some("199.000100"),
    );
    slack.dm(USER, "QUESTION-2 after restart", "200.000200", Some(root));
    peer.wait_for("/api/chat.postMessage", 2);
    slack.dm(USER, "QUESTION-3 after restart", "200.000300", Some(root));
    let posts = peer.wait_for("/api/chat.postMessage", 3);
    service.kill();
    assert_eq!(posts[1].body["thread_ts"], root);
    assert!(
        posts[1].body["text"]
            .as_str()
            .unwrap()
            .starts_with("ANSWER-2 ")
    );
    let asked = peer.seen("/v1/messages");
    assert_eq!(asked.len(), 3);
    assert_eq!(
        asked[1].body["messages"],
        json!([
            {"role": "user", "content": "QUESTION-1 original"},
            {"role": "assistant", "content": "ANSWER-1 from the model: <!here> & co"},
            {"role": "user", "content": "QUESTION-2 after restart"},
        ])
    );
    assert_eq!(
        asked[2].body["messages"],
        json!([
            {"role": "user", "content": "QUESTION-1 original"},
            {"role": "assistant", "content": "ANSWER-1 from the model: <!here> & co"},
            {"role": "user", "content": "QUESTION-2 after restart"},
            {"role": "assistant", "content": "ANSWER-2 from the model: <!here> & co"},
            {"role": "user", "content": "QUESTION-3 after restart"},
        ])
    );
    assert_eq!(peer.seen("/api/assistant.threads.setStatus").len(), 3);
    let log = home.stderr();
    assert_clean(&log);
    let duplicate = "hex-server: assistant: duplicate message ignored";
    assert_eq!(
        log.lines().filter(|line| *line == duplicate).count(),
        3,
        "{log}"
    );
    assert!(
        log.contains("event ignored: an edit, deletion or system message"),
        "{log}"
    );

    for (count, team) in [(4, TEAM), (5, "T0OTHER")] {
        let channel = "D0OTHER";
        let config = home.configure(peer.port, |c| c.replace(DM, channel).replace(TEAM, team));
        let service = home.spawn(&config, &TOKENS);
        let mut slack = ws.next();
        slack.event(
            team,
            json!({
                "type": "message", "user": USER, "ts": root, "channel": channel,
                "channel_type": "im", "text": "QUESTION-1 new scope",
            }),
        );
        let posts = peer.wait_for("/api/chat.postMessage", count);
        service.kill();
        assert_eq!(posts[count - 1].body["channel"], channel);
        assert!(
            posts[count - 1].body["text"]
                .as_str()
                .unwrap()
                .starts_with(&format!("ANSWER-{count} "))
        );
        assert_eq!(
            peer.seen("/v1/messages")[count - 1].body["messages"],
            json!([
                {"role": "user", "content": "QUESTION-1 new scope"},
            ])
        );
        assert_clean(&home.stderr());
    }
}

#[test]
fn a_question_interrupted_in_the_model_is_kept_but_not_reprocessed() {
    let ws = WsPeer::start();
    let peer = HttpPeer::start(ws.port);
    let home = Home::new();
    let config = home.configure(peer.port, |c| c);
    let root = "200.000100";

    peer.set(Typing::Unsupported, Model::Stalled);
    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    slack.dm(USER, "QUESTION-1 interrupted", root, None);
    peer.wait_for("/v1/messages", 1);
    service.kill();
    assert!(peer.seen("/api/chat.postMessage").is_empty());
    peer.set(Typing::Unsupported, Model::Answers);

    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    slack.dm(USER, "QUESTION-1 interrupted", root, None);
    slack.dm(USER, "QUESTION-2 follow-up", "200.000200", Some(root));
    let posts = peer.wait_for("/api/chat.postMessage", 1);
    service.kill();
    let asked = peer.seen("/v1/messages");
    assert_eq!(asked.len(), 2);
    assert_eq!(peer.seen("/api/assistant.threads.setStatus").len(), 2);
    assert_eq!(posts[0].body["thread_ts"], root);
    assert_eq!(
        asked[1].body["messages"],
        json!([
            {"role": "user", "content": "QUESTION-1 interrupted"},
            {"role": "user", "content": "QUESTION-2 follow-up"},
        ])
    );
    assert_clean(&home.stderr());
}

#[test]
fn a_storage_failure_posts_only_the_apology_and_logs_a_safe_cause() {
    let ws = WsPeer::start();
    let peer = HttpPeer::start(ws.port);
    peer.set(Typing::Unsupported, Model::LongAnswer);
    let home = Home::new();
    let config = home.configure(peer.port, |c| c);
    drop(SqliteConversationStore::open(&home.state()).unwrap());
    // Offset 36 is SQLite's freelist page count. Only the long answer needs an overflow page.
    File::options()
        .write(true)
        .open(home.state().join("conversations.sqlite"))
        .unwrap()
        .write_all_at(&u32::MAX.to_be_bytes(), 36)
        .unwrap();
    let service = home.spawn(&config, &TOKENS);
    let mut slack = ws.next();
    slack.dm(
        USER,
        "QUESTION-1 answer write will fail",
        "200.000100",
        None,
    );
    let posts = peer.wait_for("/api/chat.postMessage", 1);
    assert!(
        posts[0].body["text"] == FAILURE_REPLY,
        "expected the apology, not the unrecorded model answer"
    );
    // SAFETY: plain kill(2) on our own child's pid. Join so the diagnostic is flushed.
    assert_eq!(unsafe { libc::kill(service.pid(), libc::SIGTERM) }, 0);
    assert_eq!(service.exit_code(), Some(0));
    assert_eq!(peer.seen("/v1/messages").len(), 1);
    assert_eq!(peer.seen("/api/chat.postMessage").len(), 1);
    let log = home.stderr();
    assert_clean(&log);
    let failures: Vec<_> = log
        .lines()
        .filter(|line| line.contains("conversation storage failed"))
        .collect();
    assert_eq!(
        failures,
        ["hex-server: assistant: conversation storage failed: cannot record an answer: damaged"]
    );
}
