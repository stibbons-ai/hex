//! Process harness: a real restate-server and worker binary, killed with SIGKILL and restarted
//! against the same state, plus a scripted Anthropic-format model peer on loopback.
//!
//! Adapted from spike #81's harness (server settings, leader wait) and #82's model peer.
//! `harness:` panics are setup or environment failures; `engine:` assertion messages are
//! observed property violations.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub const RESTATE_VERSION: &str = "1.8.2";
const PARTITIONS: usize = 4;
const SPIKE_DIR: &str = env!("CARGO_MANIFEST_DIR");

/// A fresh state and log directory for one test (ignored by git, wiped on the next run).
pub fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(SPIKE_DIR).join("target/spike-83").join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("harness: scratch dir");
    dir
}

pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("harness: free port")
        .port()
}

/// Polls `check` until it yields a value; panics as inconclusive after `timeout`.
pub fn eventually<T>(what: &str, timeout: Duration, mut check: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(
            start.elapsed() < timeout,
            "harness: timed out waiting for {what} after {timeout:?}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

/// Appends one line to the test's evidence log.
pub fn evidence(dir: &Path, line: impl std::fmt::Display) {
    let mut file = File::options()
        .create(true)
        .append(true)
        .open(dir.join("evidence.log"))
        .expect("harness: evidence log");
    writeln!(file, "{line}").expect("harness: evidence log");
}

/// A child process whose stdout lines are teed to `<name>.out` and offered to the test.
pub struct Process {
    name: String,
    child: Child,
    lines: Receiver<String>,
    seen: Vec<String>,
}

impl Process {
    pub fn spawn(name: &str, command: &mut Command, dir: &Path) -> Self {
        let log = |suffix: &str| {
            File::options()
                .create(true)
                .append(true)
                .open(dir.join(format!("{name}.{suffix}")))
                .expect("harness: process log")
        };
        let mut out = log("out");
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(log("err"))
            .spawn()
            .unwrap_or_else(|e| panic!("harness: spawn {name}: {e}"));
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, lines) = channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = writeln!(out, "{line}");
                let _ = tx.send(line);
            }
        });
        Self {
            name: name.to_owned(),
            child,
            lines,
            seen: Vec::new(),
        }
    }

    /// Waits for a stdout line starting with `prefix`, including lines seen earlier.
    pub fn wait_line(&mut self, prefix: &str, timeout: Duration) -> String {
        if let Some(line) = self.seen.iter().find(|l| l.starts_with(prefix)) {
            return line.clone();
        }
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => {
                    self.seen.push(line.clone());
                    if line.starts_with(prefix) {
                        return line;
                    }
                }
                Err(_) => panic!(
                    "harness: {}: no `{prefix}` line within {timeout:?} (exit: {:?})",
                    self.name,
                    self.child.try_wait().ok().flatten()
                ),
            }
        }
    }

    /// Every stdout line so far.
    pub fn lines(&mut self) -> &[String] {
        while let Ok(line) = self.lines.try_recv() {
            self.seen.push(line);
        }
        &self.seen
    }

    /// SIGKILL, then reap: no shutdown hook runs.
    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.kill();
    }
}

/// restate-server from `RESTATE_SERVER_BIN`, else where spike #81's fetch script puts it.
fn restate_server_binary() -> PathBuf {
    let path = std::env::var_os("RESTATE_SERVER_BIN").map_or_else(
        || Path::new(SPIKE_DIR).join("../81-intake-recovery/.tools/restate-server"),
        PathBuf::from,
    );
    let version = Command::new(&path).arg("--version").output().map_or_else(
        |e| e.to_string(),
        |o| String::from_utf8_lossy(&o.stdout).trim().to_owned(),
    );
    assert_eq!(
        version,
        format!("restate-server {RESTATE_VERSION}"),
        "harness: restate-server {RESTATE_VERSION} not runnable at {}; run ../81-intake-recovery/scripts/fetch-restate-server.sh",
        path.display()
    );
    path
}

/// One self-hosted restate-server with fixed loopback ports, restartable on its state dir.
pub struct Server {
    dir: PathBuf,
    process: Option<Process>,
    starts: usize,
    fabric: u16,
    pub admin: u16,
    pub ingress: u16,
}

impl Server {
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_owned(),
            process: None,
            starts: 0,
            fabric: free_port(),
            admin: free_port(),
            ingress: free_port(),
        }
    }

    /// Starts the server and waits for health and a leader on every partition.
    pub fn start(&mut self) {
        self.starts += 1;
        let mut command = Command::new(restate_server_binary());
        command
            .arg("--no-logo")
            .current_dir(&self.dir)
            .env_clear()
            .env("RESTATE_BASE_DIR", self.dir.join("restate"))
            .env("RESTATE_NODE_NAME", "spike83")
            .env("RESTATE_LISTEN_MODE", "tcp")
            .env("RESTATE_BIND_ADDRESS", format!("127.0.0.1:{}", self.fabric))
            .env(
                "RESTATE_ADVERTISED_ADDRESS",
                format!("http://127.0.0.1:{}/", self.fabric),
            )
            .env(
                "RESTATE_ADMIN__BIND_ADDRESS",
                format!("127.0.0.1:{}", self.admin),
            )
            .env(
                "RESTATE_INGRESS__BIND_ADDRESS",
                format!("127.0.0.1:{}", self.ingress),
            )
            .env("RESTATE_DISABLE_TELEMETRY", "true")
            .env("RESTATE_ADMIN__DISABLE_WEB_UI", "true")
            .env("RESTATE_DISABLE_PROMETHEUS", "true")
            .env("RESTATE_DEFAULT_NUM_PARTITIONS", PARTITIONS.to_string())
            .env("RESTATE_LOG_FORMAT", "compact")
            .env("RESTATE_LOG_DISABLE_ANSI_CODES", "true")
            // Short endpoint backoff so recovery shows within the test.
            .env("RESTATE_DEFAULT_RETRY_POLICY__MAX_INTERVAL", "2s");
        let name = format!("restate-server-{}", self.starts);
        let process = self
            .process
            .insert(Process::spawn(&name, &mut command, &self.dir));
        for (port, path) in [(self.admin, "/health"), (self.ingress, "/restate/health")] {
            eventually("restate-server health", Duration::from_secs(60), || {
                http(port, "GET", path, None)
                    .ok()
                    .filter(|(s, _)| *s == 200)
            });
        }
        // Health precedes partition leadership; wait for a leader on every partition.
        eventually(
            "restate-server partition leaders",
            Duration::from_secs(60),
            || {
                let lines = process.lines();
                (0..PARTITIONS)
                    .all(|n| {
                        let tail = format!(" partition_id={n}");
                        lines.iter().any(|l| {
                            l.contains("Processor became leader of epoch") && l.ends_with(&tail)
                        })
                    })
                    .then_some(())
            },
        );
    }

    pub fn kill(&mut self) {
        if let Some(mut process) = self.process.take() {
            process.kill();
        }
    }

    pub fn register(&self, worker_port: u16) {
        let body = json!({ "uri": format!("http://127.0.0.1:{worker_port}") }).to_string();
        let (status, reply) =
            http(self.admin, "POST", "/deployments", Some(&body)).expect("harness: register");
        assert!(
            (200..300).contains(&status),
            "harness: register {status} {reply}"
        );
    }

    /// Starts the Conversation workflow through ingress.
    pub fn start_conversation(&self, key: &str, input: &Value) {
        let path = format!("/ConversationFlow/{key}/run/send");
        let (status, reply) =
            http(self.ingress, "POST", &path, Some(&input.to_string())).expect("harness: send");
        assert!(
            (200..300).contains(&status),
            "harness: send {status} {reply}"
        );
    }

    /// The workflow's output once it completed, `Err` with the message if it failed
    /// terminally. Ingress marks a terminal failure with `"source":"invocation"`; anything
    /// else (470 not completed, 404, ingress errors, no connection) is `None`: not yet.
    pub fn output(&self, key: &str) -> Option<Result<Value, String>> {
        let path = format!("/restate/workflow/ConversationFlow/{key}/output");
        let (status, body) = http(self.ingress, "GET", &path, None).ok()?;
        let body: Value = serde_json::from_str(&body).ok()?;
        match status {
            200 => Some(Ok(body)),
            _ if body["source"] == "invocation" => {
                Some(Err(body["message"].as_str().unwrap_or_default().to_owned()))
            }
            _ => None,
        }
    }

    /// Raw rows of an admin SQL query, for the evidence log.
    pub fn query(&self, sql: &str) -> String {
        let body = json!({ "query": sql }).to_string();
        match http(self.admin, "POST", "/query", Some(&body)) {
            Ok((_, reply)) => reply,
            Err(e) => format!("query failed: {e}"),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.kill();
    }
}

/// One HTTP/1.0 exchange on loopback (no chunked replies): status and body.
pub fn http(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> std::io::Result<(u16, String)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let body = body.unwrap_or("");
    write!(
        stream,
        "{method} {path} HTTP/1.0\r\nHost: 127.0.0.1\r\naccept: application/json\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    let (head, body) = reply.split_once("\r\n\r\n").unwrap_or((&reply, ""));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| std::io::Error::other(format!("bad reply `{head}`")))?;
    Ok((status, body.to_owned()))
}

type Responder = dyn Fn(&Value) -> Value + Send + Sync;

/// A scripted Anthropic Messages peer that records every request body. It lives in the test
/// process, so it survives every worker and server kill.
pub struct ModelPeer {
    pub url: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl ModelPeer {
    pub fn start(respond: impl Fn(&Value) -> Value + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("harness: model peer");
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let respond: Arc<Responder> = Arc::new(respond);
        let seen = Arc::clone(&requests);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (seen, respond) = (Arc::clone(&seen), Arc::clone(&respond));
                thread::spawn(move || serve(stream, &seen, &*respond));
            }
        });
        Self { url, requests }
    }

    pub fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

fn serve(stream: TcpStream, seen: &Mutex<Vec<Value>>, respond: &Responder) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut length = 0;
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap_or(0) > 2 {
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap();
        }
        line.clear();
    }
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let body: Value = serde_json::from_slice(&body).unwrap();
    seen.lock().unwrap().push(body.clone());
    let turn = respond(&body);
    let mut stream = stream;
    if let Some(location) = turn["redirect"].as_str() {
        let _ = write!(
            stream,
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        );
        return;
    }
    let reply = json!({
        "id": "msg_spike", "type": "message", "role": "assistant", "model": "spike-model",
        "content": turn["content"], "stop_reason": turn["stop_reason"],
        "stop_sequence": null, "usage": {"input_tokens": 1, "output_tokens": 1}
    })
    .to_string();
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
        reply.len()
    );
}
