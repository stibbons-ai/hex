//! Spike #81 harness: runs the real engine binaries (and, for Restate, a real restate-server)
//! as separate processes, kills them with SIGKILL and restarts them against the same state.
//!
//! An `engine:` panic is an observed property violation: a snapshot the engine returned
//! contradicted an assertion. [`HarnessError::Setup`] and [`HarnessError::Process`] are
//! harness or environment failures. [`HarnessError::Timeout`] is inconclusive: a deadline
//! passed before a marker or state appeared, which an engine that lost or stalled work and a
//! slow or broken harness both produce. Its message carries the last progress snapshot where
//! there is one; the test's `evidence.log` and process logs tell the two apart.

use std::fmt;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::LazyLock;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use application::{Acceptance, Intake, Progress};

pub mod scenarios;

#[derive(Debug)]
pub enum HarnessError {
    Setup(String),
    Process(String),
    Timeout(String),
}

impl fmt::Display for HarnessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Setup(m) => write!(f, "harness setup failed: {m}"),
            Self::Process(m) => write!(f, "harness process failed: {m}"),
            Self::Timeout(m) => write!(f, "harness timed out: {m}"),
        }
    }
}

impl std::error::Error for HarnessError {}

impl From<std::io::Error> for HarnessError {
    fn from(e: std::io::Error) -> Self {
        Self::Setup(e.to_string())
    }
}

pub type Result<T, E = HarnessError> = std::result::Result<T, E>;

const SPIKE_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/..");

/// Builds both engine binaries once per test process, with the lockfile enforced, and
/// returns the executable cargo reports (the target directory may be configured elsewhere).
pub fn binary(name: &str) -> Result<PathBuf> {
    static BUILT: LazyLock<Result<Vec<PathBuf>, String>> = LazyLock::new(|| {
        let output = Command::new(env!("CARGO"))
            .args([
                "build",
                "--locked",
                "--bins",
                "-p",
                "engine-durare",
                "-p",
                "engine-restate",
            ])
            .arg("--message-format=json-render-diagnostics")
            .current_dir(SPIKE_DIR)
            .stderr(Stdio::inherit())
            .output()
            .map_err(|e| e.to_string())?;
        if !output.status.success() {
            return Err(format!("cargo build exited {}", output.status));
        }
        Ok(output
            .stdout
            .split(|&b| b == b'\n')
            .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
            .filter_map(|message| message["executable"].as_str().map(PathBuf::from))
            .collect())
    });
    let built = BUILT.as_ref().map_err(|e| HarnessError::Setup(e.clone()))?;
    built
        .iter()
        .find(|path| path.file_name().is_some_and(|f| f == name))
        .cloned()
        .ok_or_else(|| HarnessError::Setup(format!("cargo built no {name}")))
}

/// A fresh state and log directory for one test, under the spike folder (ignored by git).
pub fn scratch(name: &str) -> Result<PathBuf> {
    let dir = Path::new(SPIKE_DIR).join("target/spike-81").join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| HarnessError::Setup(e.to_string()))?;
    Ok(dir)
}

pub fn free_port() -> Result<u16> {
    let listener =
        TcpListener::bind("127.0.0.1:0").map_err(|e| HarnessError::Setup(e.to_string()))?;
    Ok(listener
        .local_addr()
        .map_err(|e| HarnessError::Setup(e.to_string()))?
        .port())
}

/// Polls `check` until it yields a value or `timeout` passes.
pub fn eventually<T>(
    what: &str,
    timeout: Duration,
    mut check: impl FnMut() -> Result<Option<T>>,
) -> Result<T> {
    let start = Instant::now();
    loop {
        if let Some(value) = check()? {
            return Ok(value);
        }
        if start.elapsed() > timeout {
            return Err(HarnessError::Timeout(format!("{what} after {timeout:?}")));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A child process whose stdout lines are teed to a log and offered to the test.
pub struct Process {
    name: String,
    child: Child,
    lines: Receiver<String>,
    seen: Vec<String>,
}

impl Process {
    pub fn spawn(name: &str, command: &mut Command, log_dir: &Path) -> Result<Self> {
        let log = |suffix: &str| {
            File::options()
                .create(true)
                .append(true)
                .open(log_dir.join(format!("{name}.{suffix}")))
                .map_err(|e| HarnessError::Setup(e.to_string()))
        };
        let mut stdout_log = log("out")?;
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(log("err")?)
            .spawn()
            .map_err(|e| HarnessError::Process(format!("{name}: {e}")))?;
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout)
                .lines()
                .map_while(std::io::Result::ok)
            {
                let _ = writeln!(stdout_log, "{line}");
                let _ = tx.send(line);
            }
        });
        Ok(Self {
            name: name.to_owned(),
            child,
            lines,
            seen: Vec::new(),
        })
    }

    /// Waits for a stdout line starting with `prefix`, including lines seen earlier.
    pub fn wait_line(&mut self, prefix: &str, timeout: Duration) -> Result<String> {
        if let Some(line) = self.seen.iter().find(|l| l.starts_with(prefix)) {
            return Ok(line.clone());
        }
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => {
                    self.seen.push(line.clone());
                    if line.starts_with(prefix) {
                        return Ok(line);
                    }
                }
                Err(_) => {
                    let status = self.child.try_wait().ok().flatten();
                    return Err(HarnessError::Timeout(format!(
                        "{}: no `{prefix}` line within {timeout:?} (exit: {status:?})",
                        self.name
                    )));
                }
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

/// Runs a one-shot command of an engine binary and returns its single stdout line.
fn one_shot(command: &mut Command) -> Result<String> {
    let output = command
        .output()
        .map_err(|e| HarnessError::Process(e.to_string()))?;
    if !output.status.success() {
        return Err(HarnessError::Process(format!(
            "{command:?} exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn parse<T: serde::de::DeserializeOwned>(line: &str) -> Result<T> {
    serde_json::from_str(line)
        .map_err(|e| HarnessError::Process(format!("unparsable `{line}`: {e}")))
}

/// What a worker runs with. Only the fault injections differ between the first and later starts.
#[derive(Clone, Copy)]
pub struct WorkerSpec {
    pub peer: SocketAddr,
    pub deadline: Duration,
    pub attempts: u32,
    pub variant: &'static str,
    pub halt_after: Option<usize>,
    pub halt_after_effect: bool,
}

impl WorkerSpec {
    fn args(&self, command: &mut Command) {
        command
            .args(["--peer", &self.peer.to_string()])
            .args(["--deadline-ms", &self.deadline.as_millis().to_string()])
            .args(["--attempts", &self.attempts.to_string()])
            .args(["--variant", self.variant]);
        if let Some(n) = self.halt_after {
            command.args(["--halt-after", &n.to_string()]);
        }
        if self.halt_after_effect {
            command.args(["--halt-after-effect", "yes"]);
        }
    }
}

/// One engine candidate behind the shared process contract.
pub trait Engine {
    /// Starts the worker (and any engine infrastructure not yet running); returns once READY.
    fn start(&mut self, spec: WorkerSpec) -> Result<()>;
    /// SIGKILLs the worker and, for an engine server, the server too.
    fn kill(&mut self);
    /// SIGKILLs only the worker; an engine server stays up and keeps accepting.
    fn stop_worker(&mut self) -> Result<()>;
    /// Restarts killed engine infrastructure without a worker, to read durable state.
    fn restart_infrastructure(&mut self) -> Result<()>;
    fn worker(&mut self) -> &mut Process;
    /// `<binary> <sub> <engine endpoints>` for one-shot commands.
    fn command(&self, sub: &str) -> Result<Command>;
    fn log_dir(&self) -> &Path;

    /// [`Engine::command`] for one Intake.
    fn intake_command(&self, sub: &str, intake: &Intake) -> Result<Command> {
        let mut command = self.command(sub)?;
        command
            .args([
                "--message-id",
                &format!("<{}>", intake.message_id().as_str()),
            ])
            .args([
                "--documents",
                &intake.document_received().count().to_string(),
            ]);
        Ok(command)
    }

    fn accept(&self, intake: &Intake) -> Result<Acceptance> {
        parse(&one_shot(&mut self.intake_command("accept", intake)?)?)
    }

    /// Runs `n` acceptance processes at once.
    fn accept_concurrently(&self, intake: &Intake, n: usize) -> Result<Vec<Acceptance>> {
        let commands = (0..n)
            .map(|_| self.intake_command("accept", intake))
            .collect::<Result<Vec<_>>>()?;
        std::thread::scope(|s| {
            let runs: Vec<_> = commands
                .into_iter()
                .map(|mut c| s.spawn(move || one_shot(&mut c)))
                .collect();
            runs.into_iter()
                .map(|r| parse(&r.join().expect("accept thread")?))
                .collect()
        })
    }

    fn progress(&self, intake: &Intake) -> Result<Progress> {
        parse(&one_shot(&mut self.intake_command("progress", intake)?)?)
    }

    /// Engine-specific raw state for the evidence log.
    fn diagnose(&self, intake: &Intake) -> Result<String> {
        one_shot(&mut self.intake_command("diagnose", intake)?)
    }
}

pub struct Durare {
    dir: PathBuf,
    db: String,
    app_version: &'static str,
    worker: Option<Process>,
    starts: usize,
}

impl Durare {
    pub fn new(test: &str) -> Result<Self> {
        let dir = scratch(&format!("durare-{test}"))?;
        let db = format!("sqlite:{}?mode=rwc", dir.join("state.db").display());
        Ok(Self {
            dir,
            db,
            app_version: "spike-81",
            worker: None,
            starts: 0,
        })
    }

    /// The application version later starts stamp and recover.
    pub fn set_app_version(&mut self, version: &'static str) {
        self.app_version = version;
    }

    /// Durare's `verify_replay` of the Intake's history against the `spec` code: its report
    /// line (the replayed body still prints its own markers before it).
    pub fn verify(&self, intake: &Intake, spec: WorkerSpec) -> Result<String> {
        let mut command = self.intake_command("verify", intake)?;
        spec.args(&mut command);
        Ok(one_shot(&mut command)?
            .lines()
            .last()
            .unwrap_or_default()
            .to_owned())
    }
}

impl Engine for Durare {
    fn start(&mut self, spec: WorkerSpec) -> Result<()> {
        self.starts += 1;
        let mut command = self.command("worker")?;
        spec.args(&mut command);
        let mut worker =
            Process::spawn(&format!("worker-{}", self.starts), &mut command, &self.dir)?;
        worker.wait_line("READY", Duration::from_secs(30))?;
        self.worker = Some(worker);
        Ok(())
    }

    fn kill(&mut self) {
        if let Some(worker) = &mut self.worker {
            worker.kill();
        }
    }

    fn stop_worker(&mut self) -> Result<()> {
        self.kill();
        Ok(())
    }

    fn restart_infrastructure(&mut self) -> Result<()> {
        Ok(())
    }

    fn worker(&mut self) -> &mut Process {
        self.worker.as_mut().expect("worker started")
    }

    fn command(&self, sub: &str) -> Result<Command> {
        let mut command = Command::new(binary("intake-durare")?);
        command
            .arg(sub)
            .args(["--db", &self.db])
            .args(["--app-version", self.app_version]);
        Ok(command)
    }

    fn diagnose(&self, intake: &Intake) -> Result<String> {
        let mut command = Command::new("sqlite3");
        let ids: Vec<String> = std::iter::once(intake.id().uuid())
            .chain(intake.document_received().map(|e| e.id.uuid()))
            .map(|u| format!("'{u}'"))
            .collect();
        command
            .arg("-json")
            .arg(self.dir.join("state.db"))
            .arg(format!(
                "SELECT workflow_uuid, name, status, error, recovery_attempts, application_version \
             FROM workflow_status WHERE workflow_uuid IN ({})",
                ids.join(",")
            ));
        one_shot(&mut command)
    }

    fn log_dir(&self) -> &Path {
        &self.dir
    }
}

pub const RESTATE_VERSION: &str = "1.8.2";

/// `RESTATE_DEFAULT_NUM_PARTITIONS` for every test server.
const PARTITIONS: usize = 4;

/// restate-server from `RESTATE_SERVER_BIN`, else where `scripts/fetch-restate-server.sh` puts it.
pub fn restate_server_binary() -> Result<PathBuf> {
    let path = match std::env::var_os("RESTATE_SERVER_BIN") {
        Some(path) => PathBuf::from(path),
        None => Path::new(SPIKE_DIR).join(".tools/restate-server"),
    };
    let version = one_shot(Command::new(&path).arg("--version")).map_err(|e| {
        HarnessError::Setup(format!(
            "restate-server {RESTATE_VERSION} not runnable at {} ({e}); run scripts/fetch-restate-server.sh",
            path.display()
        ))
    })?;
    if version != format!("restate-server {RESTATE_VERSION}") {
        return Err(HarnessError::Setup(format!(
            "expected restate-server {RESTATE_VERSION}, found `{version}`"
        )));
    }
    Ok(path)
}

pub struct Restate {
    dir: PathBuf,
    server_env: Vec<(&'static str, &'static str)>,
    server: Option<Process>,
    server_starts: usize,
    fabric: u16,
    admin: u16,
    ingress: u16,
    worker_port: u16,
    worker: Option<Process>,
    starts: usize,
    registered: bool,
}

impl Restate {
    pub fn new(test: &str) -> Result<Self> {
        Ok(Self {
            dir: scratch(&format!("restate-{test}"))?,
            server_env: Vec::new(),
            server: None,
            server_starts: 0,
            fabric: free_port()?,
            admin: free_port()?,
            ingress: free_port()?,
            worker_port: free_port()?,
            worker: None,
            starts: 0,
            registered: false,
        })
    }

    /// Extra restate-server configuration for every later server start.
    pub fn with_server_env(mut self, key: &'static str, value: &'static str) -> Self {
        self.server_env.push((key, value));
        self
    }

    /// Whether any restate-server log of this test contains `text`.
    pub fn server_logged(&self, text: &str) -> bool {
        (1..=self.server_starts).any(|n| {
            ["out", "err"].iter().any(|suffix| {
                fs::read_to_string(self.dir.join(format!("restate-server-{n}.{suffix}")))
                    .is_ok_and(|log| log.contains(text))
            })
        })
    }

    fn admin_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.admin)
    }

    fn start_server(&mut self) -> Result<()> {
        self.server_starts += 1;
        let mut command = Command::new(restate_server_binary()?);
        command
            .arg("--no-logo")
            .current_dir(&self.dir)
            .env_clear()
            .env("RESTATE_BASE_DIR", self.dir.join("restate"))
            .env("RESTATE_NODE_NAME", "spike81")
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
            // Keep the endpoint retry backoff short so recovery is observable within the test.
            .env("RESTATE_DEFAULT_RETRY_POLICY__MAX_INTERVAL", "2s")
            .envs(self.server_env.iter().copied());
        let name = format!("restate-server-{}", self.server_starts);
        self.server = Some(Process::spawn(&name, &mut command, &self.dir)?);
        for (port, path) in [(self.admin, "/health"), (self.ingress, "/restate/health")] {
            eventually("restate-server health", Duration::from_secs(60), || {
                Ok(http_ok(port, path).then_some(()))
            })?;
        }
        // Health precedes partition leadership, and a state query fails while any partition it
        // touches has no leader. Wait until this start's log shows a leader for every partition.
        let server = self.server.as_mut().expect("server just started");
        eventually(
            "restate-server leaders for every partition",
            Duration::from_secs(60),
            || {
                let lines = server.lines();
                Ok((0..PARTITIONS)
                    .all(|n| {
                        let tail = format!(" partition_id={n}");
                        lines.iter().any(|l| {
                            l.contains("Processor became leader of epoch") && l.ends_with(&tail)
                        })
                    })
                    .then_some(()))
            },
        )?;
        evidence(
            self,
            format_args!(
                "{name}: leader logged for all {PARTITIONS} partitions; state queries next"
            ),
        );
        let probe = scenarios::intake("readiness-probe");
        eventually(
            "restate-server state queries",
            Duration::from_secs(60),
            || Ok(self.diagnose(&probe).ok()),
        )?;
        Ok(())
    }

    /// Starts another worker on its own port and registers it as a new deployment.
    pub fn start_deployment(&mut self, name: &str, spec: WorkerSpec) -> Result<Process> {
        let port = free_port()?;
        let worker = self.spawn_worker(name, port, spec)?;
        self.register(port)?;
        Ok(worker)
    }

    fn spawn_worker(&self, name: &str, port: u16, spec: WorkerSpec) -> Result<Process> {
        let mut command = Command::new(binary("intake-restate")?);
        command
            .arg("worker")
            .args(["--listen", &format!("127.0.0.1:{port}")]);
        spec.args(&mut command);
        let mut worker = Process::spawn(name, &mut command, &self.dir)?;
        let ready = worker.wait_line("READY", Duration::from_secs(30))?;
        evidence(self, format_args!("{name} {} ({})", ready, spec.variant));
        Ok(worker)
    }

    fn register(&self, port: u16) -> Result<()> {
        let mut command = Command::new(binary("intake-restate")?);
        command
            .arg("register")
            .args(["--admin", &self.admin_url()])
            .args(["--endpoint", &format!("http://127.0.0.1:{port}")]);
        let registered = one_shot(&mut command)?;
        evidence(self, format_args!("port {port} {registered}"));
        Ok(())
    }
}

impl Engine for Restate {
    fn start(&mut self, spec: WorkerSpec) -> Result<()> {
        self.restart_infrastructure()?;
        self.starts += 1;
        self.worker =
            Some(self.spawn_worker(&format!("worker-{}", self.starts), self.worker_port, spec)?);
        if !self.registered {
            self.register(self.worker_port)?;
            self.registered = true;
        }
        Ok(())
    }

    fn kill(&mut self) {
        if let Some(worker) = &mut self.worker {
            worker.kill();
        }
        if let Some(mut server) = self.server.take() {
            server.kill();
        }
    }

    /// Also proves the registered endpoint is gone: a connection to its port is refused.
    fn stop_worker(&mut self) -> Result<()> {
        if let Some(worker) = &mut self.worker {
            worker.kill();
        }
        if TcpStream::connect(("127.0.0.1", self.worker_port)).is_ok() {
            return Err(HarnessError::Process(format!(
                "worker endpoint 127.0.0.1:{} still accepts connections",
                self.worker_port
            )));
        }
        evidence(
            self,
            format_args!(
                "worker stopped; endpoint 127.0.0.1:{} refuses connections",
                self.worker_port
            ),
        );
        Ok(())
    }

    fn restart_infrastructure(&mut self) -> Result<()> {
        if self.server.is_none() {
            self.start_server()?;
        }
        Ok(())
    }

    fn worker(&mut self) -> &mut Process {
        self.worker.as_mut().expect("worker started")
    }

    fn command(&self, sub: &str) -> Result<Command> {
        let mut command = Command::new(binary("intake-restate")?);
        command
            .arg(sub)
            .args(["--admin", &self.admin_url()])
            .args(["--ingress", &format!("http://127.0.0.1:{}", self.ingress)]);
        Ok(command)
    }

    fn log_dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Restate {
    fn drop(&mut self) {
        self.kill();
    }
}

/// `GET path` over HTTP/1.1 on loopback; true on a 200.
fn http_ok(port: u16, path: &str) -> bool {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    if write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .is_err()
    {
        return false;
    }
    let mut head = [0u8; 12];
    stream.read_exact(&mut head).is_ok() && head.ends_with(b"200")
}

/// Appends one line to the test's evidence log.
pub fn evidence(engine: &impl Engine, line: impl fmt::Display) {
    let path = engine.log_dir().join("evidence.log");
    if let Ok(mut file) = File::options().create(true).append(true).open(path) {
        let _ = writeln!(file, "{line}");
    }
}
