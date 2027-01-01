//! Kill-and-recover walkthrough over real processes, a real control socket and a real SQLite
//! file in an isolated temporary directory.
//!
//! The production `hex-server` composes no operations and `hex-cli` has no `start`, so neither
//! can start any (see walkthrough.rs, cli.rs). This test binary runs itself in two
//! verification-only roles, existing only in this test target:
//! - `--verification-server`: the service composed by `hex_server::run` with the SQLite ledger
//!   and an effect that appends to a file. Its ledger can pause the worker right after one
//!   operation's success is recorded, so a later start is accepted (committed) but not
//!   dispatched when the service is killed, or refuse its first listing of the pending runs
//!   ([`FAIL_FIRST_LISTING`]). Fixed names fail: registering [`FAIL_STORAGE`] (refused by a
//!   real schema rule) and [`FAIL_CORRUPT`], the first effect of [`FAIL_EFFECT_ONCE`] and
//!   recording the first success of [`UNRECORDED_ONCE`] or the first failure of
//!   [`UNRECORDED_FAILURE`]. While `<effects>.refuse` exists, every effect of a name starting
//!   with [`REFUSED`], and of [`UNRETRYABLE`], fails terminally with the cause it names; a real
//!   schema rule refuses retrying a failed [`UNRETRYABLE`] run. Creating `<effects>.fail-read`
//!   fails the next listing of failed runs or inspection as a store read; creating
//!   `<effects>.panic` makes the next effect panic, which stops the worker thread.
//! - `--verification-client`: a CLI that sends one `start <name>` over the control socket,
//!   bounded, and reports the reply by output and exit code. Every start goes through it.
//!
//! Recovery (listing, inspecting and retrying runs) goes through the real `hex-cli`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use hex_adapters::clock::SystemClock;
use hex_adapters::ledger::SqliteLedger;
use hex_application::{
    FAILED_PAGE, LedgerError, NewAttempt, OperationLedger, PendingRun, Perform, PerformFailed,
    Registration, Retry, RunView, StorageCause,
};
use hex_domain::{
    FailureCause, OperationAccepted, OperationFailed, OperationId, OperationName, OperationRetried,
    OperationSucceeded, RunId,
};
use hex_server::Operations;
use tempfile::TempDir;

const SERVE: &str = "--verification-server";
const CLIENT: &str = "--verification-client";
const BOUND: Duration = Duration::from_secs(10);
/// The client's total time for one start.
const CLIENT_DEADLINE: Duration = Duration::from_secs(3);
/// Longest reply the client accepts, newline included.
const MAX_REPLY: usize = 128;
/// How long the paused worker waits before it carries on, so an orphaned service ends.
const PAUSE: Duration = Duration::from_secs(30);
/// Registering this name is refused by a schema rule whose message quotes [`MARKER`].
const FAIL_STORAGE: &str = "fail-storage";
/// Registering this name fails with a corrupt stored value.
const FAIL_CORRUPT: &str = "fail-corrupt";
/// The first effect of this name in a service fails.
const FAIL_EFFECT_ONCE: &str = "fail-effect-once";
/// The first success of this name in a service is not recorded: the store reports disk full.
const UNRECORDED_ONCE: &str = "unrecorded-once";
/// Given instead of a pause name, the service's first listing of pending runs, its recovery
/// pass, finds a corrupt stored value.
const FAIL_FIRST_LISTING: &str = "fail-first-listing";
/// Stands in for raw store text that must never reach a reply or a diagnostic.
const MARKER: &str = "raw-store-text-5f1c";
/// Fails terminally while `<effects>.refuse` exists, as does every name starting with it.
const REFUSED: &str = "refused";
/// Fails terminally like [`REFUSED`]; recording its first failure in a service fails.
const UNRECORDED_FAILURE: &str = "refused-unrecorded";
/// Like [`REFUSED`], and retrying its failed run is refused by a schema rule quoting [`MARKER`].
const UNRETRYABLE: &str = "unretryable";
/// Stands in for a dependency's refusal text, which must never reach a reply or a diagnostic.
const SECRET: &str = "SENTINEL-dependency-said-7a2d";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some(SERVE) => return serve(&args[1..]),
        Some(CLIENT) => return client(&args[1..]),
        _ => {}
    }
    a_reply_the_service_sent_before_closing_is_read();
    kill_between_acceptance_and_dispatch_then_recover_only_the_pending_operation();
    the_worker_logs_failed_outcomes_and_dispatches_them_on_later_starts();
    an_unrecorded_terminal_failure_is_logged_and_replayed_under_the_same_run();
    a_terminally_failed_run_is_inspected_and_retried_once_through_the_cli();
    the_printed_continuation_lists_the_remaining_failed_runs();
    malformed_recovery_requests_and_store_failures_get_fixed_replies();
    println!("recovery walkthrough: ok");
    ExitCode::SUCCESS
}

/// Appends `<name> <operation> <run>` per effect, except the first of [`FAIL_EFFECT_ONCE`] and
/// those of [`REFUSED`] while refused; panics instead once `<effects>.panic` exists.
struct EffectsFile {
    path: PathBuf,
    failed: AtomicBool,
}

impl Perform for EffectsFile {
    fn perform(&self, run: &PendingRun) -> Result<(), PerformFailed> {
        if fs::remove_file(self.path.with_extension("panic")).is_ok() {
            panic!("verification worker stops");
        }
        if run.name.as_str() == FAIL_EFFECT_ONCE && !self.failed.swap(true, Ordering::Relaxed) {
            return Err(PerformFailed::Transient);
        }
        if run.name.as_str().starts_with(REFUSED) || run.name.as_str() == UNRETRYABLE {
            // `<cause> <dependency text>`: like a real performer, it classifies the refusal and
            // passes on only the cause.
            if let Ok(text) = fs::read_to_string(refusal(&self.path)) {
                let cause = text.split(' ').next().and_then(FailureCause::parse);
                return Err(PerformFailed::Terminal(cause.expect("a cause token")));
            }
        }
        let append = || {
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            file.write_all(format!("{} {} {}\n", run.name, run.operation, run.run).as_bytes())?;
            file.sync_all()
        };
        append().map_err(|_| PerformFailed::Transient)
    }
}

/// The SQLite ledger, plus the verification hooks described in the module docs.
struct VerificationLedger {
    inner: SqliteLedger,
    /// Pause after recording this operation's success, announcing its run in `paused`.
    pause: Option<OperationId>,
    paused: PathBuf,
    unrecorded: AtomicBool,
    unrecorded_failure: AtomicBool,
    /// Refuse the next listing.
    fail_listing: AtomicBool,
    /// While it exists, the next read of failed runs or of one run fails and removes it.
    fail_read: PathBuf,
}

impl VerificationLedger {
    fn read_fault(&self, during: &'static str) -> Result<(), LedgerError> {
        match fs::remove_file(&self.fail_read) {
            Ok(()) => Err(LedgerError::Storage {
                during,
                cause: StorageCause::Io,
            }),
            Err(_) => Ok(()),
        }
    }
}

impl OperationLedger for VerificationLedger {
    fn register(
        &self,
        name: &OperationName,
        accepted: &OperationAccepted,
    ) -> Result<Registration, LedgerError> {
        match name.as_str() {
            FAIL_CORRUPT => Err(LedgerError::Corrupt("operation state")),
            _ => self.inner.register(name, accepted),
        }
    }

    fn pending(&self) -> Result<Vec<PendingRun>, LedgerError> {
        if self.fail_listing.swap(false, Ordering::Relaxed) {
            return Err(LedgerError::Corrupt("operation state"));
        }
        self.inner.pending()
    }

    fn retry(&self, retried: &OperationRetried) -> Result<(), LedgerError> {
        self.inner.retry(retried)
    }

    fn record_failure(&self, failed: &OperationFailed) -> Result<(), LedgerError> {
        if failed.operation
            == OperationId::derive(&OperationName::parse(UNRECORDED_FAILURE).unwrap())
            && !self.unrecorded_failure.swap(true, Ordering::Relaxed)
        {
            return Err(LedgerError::Storage {
                during: "record the failure",
                cause: StorageCause::Full,
            });
        }
        self.inner.record_failure(failed)
    }

    fn failed(&self, after: Option<RunId>, limit: usize) -> Result<Vec<RunView>, LedgerError> {
        self.read_fault("list failed runs")?;
        self.inner.failed(after, limit)
    }

    fn run(&self, run: RunId) -> Result<Option<RunView>, LedgerError> {
        self.read_fault("inspect the run")?;
        self.inner.run(run)
    }

    fn retry_failed(&self, failed: RunId, next: &NewAttempt) -> Result<Retry, LedgerError> {
        self.inner.retry_failed(failed, next)
    }

    fn record_success(&self, succeeded: &OperationSucceeded) -> Result<(), LedgerError> {
        if succeeded.operation
            == OperationId::derive(&OperationName::parse(UNRECORDED_ONCE).unwrap())
            && !self.unrecorded.swap(true, Ordering::Relaxed)
        {
            return Err(LedgerError::Storage {
                during: "record the success",
                cause: StorageCause::Full,
            });
        }
        // Committed, and the ledger's mutex released, before the pause.
        self.inner.record_success(succeeded)?;
        if self.pause == Some(succeeded.operation) {
            let tmp = self.paused.with_extension("tmp");
            fs::write(&tmp, succeeded.run.to_string())
                .and_then(|()| fs::rename(&tmp, &self.paused))
                .expect("announce the pause");
            sleep(PAUSE);
        }
        Ok(())
    }
}

fn paused(effects: &Path) -> PathBuf {
    effects.with_extension("paused")
}

fn refusal(effects: &Path) -> PathBuf {
    effects.with_extension("refuse")
}

fn fail_read(effects: &Path) -> PathBuf {
    effects.with_extension("fail-read")
}

/// Opens the ledger at `path` after adding the schema rules refusing [`FAIL_STORAGE`] and
/// retries of [`UNRETRYABLE`].
fn open_state(path: &Path) -> Result<SqliteLedger, Box<dyn std::error::Error>> {
    drop(SqliteLedger::open(path)?);
    rusqlite::Connection::open(path)?.execute_batch(&format!(
        "CREATE TRIGGER IF NOT EXISTS verification_refuse BEFORE INSERT ON operations
         WHEN NEW.name = '{FAIL_STORAGE}' BEGIN SELECT RAISE(ABORT, '{MARKER}'); END;
         CREATE TRIGGER IF NOT EXISTS verification_refuse_retry BEFORE UPDATE ON operations
         WHEN OLD.name = '{UNRETRYABLE}' AND OLD.state = 'failed'
         BEGIN SELECT RAISE(ABORT, '{MARKER}'); END;"
    ))?;
    Ok(SqliteLedger::open(path)?)
}

/// `--verification-server <config> <state> <effects> [pause | fail-first-listing]`
fn serve(args: &[String]) -> ExitCode {
    let [config, state, effects, hook @ ..] = args else {
        eprintln!("usage: {SERVE} <config> <state> <effects> [pause | {FAIL_FIRST_LISTING}]");
        return ExitCode::from(2);
    };
    let inner = match open_state(Path::new(state)) {
        Ok(ledger) => ledger,
        Err(e) => {
            eprintln!("verification server: state: {e}");
            return ExitCode::FAILURE;
        }
    };
    let fail_listing = hook.first().map(String::as_str) == Some(FAIL_FIRST_LISTING);
    let ledger = VerificationLedger {
        inner,
        pause: hook
            .first()
            .filter(|_| !fail_listing)
            .map(|name| OperationId::derive(&OperationName::parse(name).unwrap())),
        paused: paused(Path::new(effects)),
        unrecorded: AtomicBool::new(false),
        unrecorded_failure: AtomicBool::new(false),
        fail_listing: AtomicBool::new(fail_listing),
        fail_read: fail_read(Path::new(effects)),
    };
    hex_server::run(
        Path::new(config),
        Some(Operations {
            ledger: &ledger,
            perform: &EffectsFile {
                path: effects.into(),
                failed: AtomicBool::new(false),
            },
            clock: &SystemClock,
        }),
        &[],
    )
}

/// `--verification-client <socket> start <name>`: prints a `started` or `error` reply line and
/// exits 0 or 1; any other failure is described on stderr, exit 1; usage errors exit 2.
fn client(args: &[String]) -> ExitCode {
    let [socket, command, name] = args else {
        eprintln!("usage: {CLIENT} <socket> start <name>");
        return ExitCode::from(2);
    };
    if command != "start" || name.contains('\n') {
        eprintln!("usage: {CLIENT} <socket> start <name>");
        return ExitCode::from(2);
    }
    match exchange(Path::new(socket), format!("start {name}\n").as_bytes()) {
        Ok(reply) if reply.starts_with("started ") => {
            print!("{reply}");
            ExitCode::SUCCESS
        }
        Ok(reply) if reply.starts_with("error ") => {
            print!("{reply}");
            ExitCode::FAILURE
        }
        Ok(_) => {
            eprintln!("verification client: unexpected reply");
            ExitCode::FAILURE
        }
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            eprintln!("verification client: hex is not running");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("verification client: control socket: {}", e.kind());
            ExitCode::FAILURE
        }
    }
}

/// Sends `request`, returns the reply line, newline included; all within [`CLIENT_DEADLINE`]
/// and [`MAX_REPLY`] bytes of printable ASCII.
fn exchange(socket: &Path, request: &[u8]) -> io::Result<String> {
    let deadline = Instant::now() + CLIENT_DEADLINE;
    let left = || {
        Some(deadline.saturating_duration_since(Instant::now()))
            .filter(|left| !left.is_zero())
            .ok_or(io::ErrorKind::TimedOut)
    };
    // `connect` has no timeout; a thread abandoned at the deadline bounds it, as in hex-cli.
    let (sender, receiver) = mpsc::channel();
    let path = socket.to_owned();
    thread::spawn(move || sender.send(UnixStream::connect(path)));
    let mut stream = receiver
        .recv_timeout(left()?)
        .map_err(|_| io::ErrorKind::TimedOut)??;
    stream.set_write_timeout(Some(left()?))?;
    stream.write_all(request)?;
    read_reply(&mut stream, deadline)
}

/// Reads the reply line from `stream` by `deadline`, also when the service already closed.
fn read_reply(stream: &mut UnixStream, deadline: Instant) -> io::Result<String> {
    let mut buf = [0u8; MAX_REPLY];
    let mut len = 0;
    // As in hex-cli: macOS refuses a read timeout once the service closed, so its buffered
    // reply is drained non-blocking instead, which cannot outlast the deadline.
    let mut closed = false;
    loop {
        if !closed {
            let left = Some(deadline.saturating_duration_since(Instant::now()))
                .filter(|left| !left.is_zero())
                .ok_or(io::ErrorKind::TimedOut)?;
            match stream.set_read_timeout(Some(left)) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
                    stream.set_nonblocking(true)?;
                    closed = true;
                }
                Err(e) => return Err(e),
            }
        }
        match stream.read(&mut buf[len..]) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => len += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // Not closed after all, and the timeout cannot be set: no complete reply.
            Err(e) if closed && e.kind() == io::ErrorKind::WouldBlock => {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            Err(e) => return Err(e),
        }
        if let Some(end) = buf[..len].iter().position(|&b| b == b'\n') {
            let line = &buf[..=end];
            return line[..end]
                .iter()
                .all(|b| (b' '..=b'~').contains(b))
                .then(|| String::from_utf8_lossy(line).into_owned())
                .ok_or(io::ErrorKind::InvalidData.into());
        }
        if len == MAX_REPLY {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
}

struct Home {
    dir: TempDir,
    starts: usize,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("hex-recovery")
            .tempdir_in("/tmp")
            .unwrap();
        // The control socket's directory must be private.
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let home = Self { dir, starts: 0 };
        fs::write(
            home.path("hex.toml"),
            format!("socket = \"{}\"\n", home.socket().display()),
        )
        .unwrap();
        home
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn socket(&self) -> PathBuf {
        self.path("hex.sock")
    }

    fn effects(&self) -> Vec<String> {
        match fs::read_to_string(self.path("effects.log")) {
            Ok(text) => text.lines().map(str::to_owned).collect(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => panic!("{e}"),
        }
    }

    /// Starts the verification service with an optional verification hook (a pause name or
    /// [`FAIL_FIRST_LISTING`]) and waits until it answers.
    fn start(&mut self, hook: Option<&str>) -> Service {
        self.starts += 1;
        let log = self.path(&format!("service-{}.log", self.starts));
        let child = Command::new(std::env::current_exe().unwrap())
            .arg(SERVE)
            .args([
                self.path("hex.toml"),
                self.path("state.sqlite"),
                self.path("effects.log"),
            ])
            .args(hook)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let mut service = Service {
            child: Some(child),
            log,
        };
        wait_until("the service answers", || {
            service.assert_running();
            UnixStream::connect(self.socket()).is_ok()
        });
        assert!(request(&self.socket(), "status").starts_with("status running "));
        service
    }
}

/// A running child process, killed if the test fails first.
struct Service {
    child: Option<Child>,
    log: PathBuf,
}

impl Service {
    fn assert_running(&mut self) {
        if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
            panic!("service exited with {status}: {}", self.output());
        }
    }

    fn output(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// Sends `signal` and waits, bounded, for the process to end.
    fn stop(self, signal: libc::c_int) -> std::process::ExitStatus {
        let pid = self.child.as_ref().unwrap().id() as libc::pid_t;
        // SAFETY: plain kill(2) on our own child's pid.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
        self.wait_bounded().status
    }

    /// Waits for the process to end; kills it and fails after [`BOUND`].
    fn wait_bounded(mut self) -> Output {
        let deadline = Instant::now() + BOUND;
        while self.child.as_mut().unwrap().try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "process did not exit: {}",
                self.output()
            );
            sleep(Duration::from_millis(10));
        }
        self.child.take().unwrap().wait_with_output().unwrap()
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + BOUND;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        sleep(Duration::from_millis(20));
    }
}

/// One raw request line, one bounded reply line: for protocol checks other than starts.
fn request(socket: &Path, line: &str) -> String {
    exchange(socket, format!("{line}\n").as_bytes()).unwrap()
}

/// What one run of the verification client printed and how it exited.
#[derive(Debug, PartialEq)]
struct Client {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Runs the verification client with `args`, bounded.
fn cli(args: &[&str]) -> Client {
    let child = Command::new(std::env::current_exe().unwrap())
        .arg(CLIENT)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = Service {
        child: Some(child),
        log: PathBuf::new(),
    }
    .wait_bounded();
    Client {
        code: output.status.code(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}

/// Starts `name` through the client; returns the outcome and the decoded, validated identities.
fn start(socket: &Path, name: &str) -> (String, OperationId, RunId) {
    let client = cli(&[socket.to_str().unwrap(), "start", name]);
    assert_eq!(
        (client.code, client.stderr.as_str()),
        (Some(0), ""),
        "{client:?}"
    );
    let fields: Vec<&str> = client.stdout.trim_end_matches('\n').split(' ').collect();
    let ["started", outcome, operation, run] = fields[..] else {
        panic!("unexpected reply to start {name}: {client:?}");
    };
    (
        outcome.to_owned(),
        operation.parse().unwrap(),
        run.parse().unwrap(),
    )
}

/// Starts `name` through the client, expecting the service to refuse with `reply`.
fn refused(socket: &Path, name: &str, reply: &str) {
    let client = cli(&[socket.to_str().unwrap(), "start", name]);
    let want = Client {
        code: Some(1),
        stdout: reply.into(),
        stderr: String::new(),
    };
    assert_eq!(client, want, "start {name}");
}

fn effect(name: &str, operation: OperationId, run: RunId) -> String {
    format!("{name} {operation} {run}")
}

/// The service may reply and close before the client re-arms its read timeout.
fn a_reply_the_service_sent_before_closing_is_read() {
    let deadline = || Instant::now() + CLIENT_DEADLINE;
    for reply in ["started accepted a b\n", "status running uptime_secs=0\n"] {
        let (mut ours, mut theirs) = UnixStream::pair().unwrap();
        theirs.write_all(reply.as_bytes()).unwrap();
        drop(theirs);
        assert_eq!(read_reply(&mut ours, deadline()).unwrap(), reply);
    }
    // Closed with only part of a line: no reply, promptly, not a hang until the deadline.
    let (mut ours, mut theirs) = UnixStream::pair().unwrap();
    theirs.write_all(b"started").unwrap();
    drop(theirs);
    let e = read_reply(&mut ours, deadline()).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
    // An open, silent service still times out at the deadline.
    let (mut ours, _theirs) = UnixStream::pair().unwrap();
    let e = read_reply(&mut ours, Instant::now() + Duration::from_millis(50)).unwrap_err();
    assert!(
        matches!(
            e.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ),
        "{e:?}"
    );
}

fn kill_between_acceptance_and_dispatch_then_recover_only_the_pending_operation() {
    let mut home = Home::new();
    let socket = home.socket();
    let paused = paused(&home.path("effects.log"));

    // First life: alpha succeeds, then the worker pauses right after recording that, so bravo
    // is accepted but never dispatched.
    let service = home.start(Some("alpha"));
    let (outcome, alpha, alpha_run) = start(&socket, "alpha");
    assert_eq!(outcome, "accepted");
    let alpha_effect = effect("alpha", alpha, alpha_run);
    wait_until("alpha's success is recorded", || paused.exists());
    assert_eq!(fs::read_to_string(&paused).unwrap(), alpha_run.to_string());
    assert_eq!(home.effects(), [alpha_effect.as_str()]);

    let (outcome, bravo, bravo_run) = start(&socket, "bravo");
    assert_eq!(outcome, "accepted");
    assert_eq!(
        start(&socket, "bravo"),
        ("already-pending".into(), bravo, bravo_run)
    );
    assert_eq!(
        start(&socket, "alpha"),
        ("already-succeeded".into(), alpha, alpha_run)
    );

    // Invalid input: refused by the service, or by the client before it connects.
    refused(&socket, "Bravo", "error invalid-name\n");
    for args in [
        &["start", "bravo"][..],
        &[socket.to_str().unwrap(), "stop", "bravo"],
    ] {
        let client = cli(args);
        assert_eq!(
            (client.code, client.stdout.as_str()),
            (Some(2), ""),
            "{client:?}"
        );
        assert!(client.stderr.starts_with("usage: "), "{client:?}");
    }
    // Every failure to start looks the same to the client; the service log tells them apart.
    refused(&socket, FAIL_STORAGE, "error unavailable\n");
    refused(&socket, FAIL_CORRUPT, "error unavailable\n");
    // With starts composed, other requests stay unknown.
    assert_eq!(request(&socket, "version"), "error unknown-request\n");
    assert_eq!(request(&socket, "start"), "error unknown-request\n");
    assert_eq!(
        home.effects(),
        [alpha_effect.as_str()],
        "bravo was dispatched"
    );

    // Killed after bravo's acceptance committed and before its dispatch.
    let log = service.log.clone();
    let status = service.stop(libc::SIGKILL);
    assert_eq!(status.signal(), Some(libc::SIGKILL), "{status}");
    let log = fs::read_to_string(log).unwrap();
    assert!(!log.contains(MARKER), "{log}");
    let failures: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("start failed"))
        .collect();
    assert_eq!(
        failures,
        [
            "hex-server: start failed: cannot register the operation: refused by a schema rule",
            "hex-server: start failed: stored operation state is invalid",
        ]
    );
    let dead = cli(&[socket.to_str().unwrap(), "start", "bravo"]);
    let want = Client {
        code: Some(1),
        stdout: String::new(),
        stderr: "verification client: hex is not running\n".into(),
    };
    assert_eq!(dead, want);

    // Second life, same state, nothing resubmitted: only bravo is dispatched, under the run it
    // was accepted with; alpha's recorded success is not repeated.
    let service = home.start(None);
    let bravo_effect = effect("bravo", bravo, bravo_run);
    let both = [alpha_effect.as_str(), bravo_effect.as_str()];
    wait_until("bravo's recovered effect", || home.effects() == both);
    // The effect is written before its success is recorded; repeated starts change nothing.
    wait_until("bravo's recovered success is recorded", || {
        start(&socket, "bravo").0 != "already-pending"
    });
    for (name, operation, run) in [("alpha", alpha, alpha_run), ("bravo", bravo, bravo_run)] {
        assert_eq!(
            start(&socket, name),
            ("already-succeeded".into(), operation, run)
        );
    }
    // A graceful stop waits for the dispatcher, so every pass the starts woke has finished.
    assert!(service.stop(libc::SIGTERM).success());
    assert_eq!(home.effects(), both);

    // Third life: nothing is pending, so a restart performs nothing. A second service on the
    // same state, even on another socket, is refused instead of dispatching beside it.
    let mut service = home.start(None);
    let other = home.path("other.toml");
    fs::write(
        &other,
        format!("socket = \"{}\"\n", home.path("other.sock").display()),
    )
    .unwrap();
    let second = Command::new(std::env::current_exe().unwrap())
        .arg(SERVE)
        .args([other, home.path("state.sqlite"), home.path("effects.log")])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let second = Service {
        child: Some(second),
        log: PathBuf::new(),
    }
    .wait_bounded();
    assert_eq!(second.status.code(), Some(1), "{second:?}");
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("in use by another process"),
        "{second:?}"
    );
    service.assert_running();
    assert!(service.stop(libc::SIGTERM).success());
    assert_eq!(home.effects(), both);
}

fn the_worker_logs_failed_outcomes_and_dispatches_them_on_later_starts() {
    let mut home = Home::new();
    let socket = home.socket();
    let service = home.start(Some(FAIL_FIRST_LISTING));

    // The recovery pass cannot list the pending runs: logged with a safe cause, and the worker
    // waits for a later wake-up. Once logged, no pass runs, so each pass below is woken by the
    // start before it.
    let listing = "hex-server: dispatch failed: stored operation state is invalid";
    wait_until("the failed listing is logged", || {
        service.output().contains(listing)
    });

    // The first effect fails: logged, and the operation stays pending under a new run, which
    // the next start's wake-up dispatches.
    let (outcome, failing, failed_run) = start(&socket, FAIL_EFFECT_ONCE);
    assert_eq!(outcome, "accepted");
    let rotated = format!("hex-server: {failed_run} failed transiently, pending under a new run");
    wait_until("the failed effect is logged", || {
        service.output().contains(&rotated)
    });
    let (outcome, operation, retry_run) = start(&socket, FAIL_EFFECT_ONCE);
    assert_eq!((outcome.as_str(), operation), ("already-pending", failing));
    assert_ne!(retry_run, failed_run);
    assert_eq!(
        hex_cli(&socket, &["inspect", &failed_run.to_string()]),
        shown(format!(
            "{failed_run} {FAIL_EFFECT_ONCE} ({failing}): retried as {retry_run}\n"
        ))
    );
    let retried = effect(FAIL_EFFECT_ONCE, failing, retry_run);
    wait_until("the new run's effect", || {
        home.effects() == [retried.as_str()]
    });
    wait_until("the new run's success is recorded", || {
        start(&socket, FAIL_EFFECT_ONCE) == ("already-succeeded".into(), failing, retry_run)
    });

    // The effect succeeds but its success is not recorded: logged, and the same worker performs
    // it again under the same run on a later wake-up. That may be one left over from the starts
    // above, so the run may already have succeeded again when the next start arrives.
    let (outcome, unrecorded, run) = start(&socket, UNRECORDED_ONCE);
    assert_eq!(outcome, "accepted");
    let kept = format!(
        "hex-server: {run} succeeded, but stays pending under the same run: cannot record the \
         success: disk full"
    );
    wait_until("the unrecorded success is logged", || {
        service.output().contains(&kept)
    });
    let (outcome, operation, same_run) = start(&socket, UNRECORDED_ONCE);
    assert!(
        matches!(outcome.as_str(), "already-pending" | "already-succeeded"),
        "{outcome}"
    );
    assert_eq!((operation, same_run), (unrecorded, run));
    wait_until("the repeated success is recorded", || {
        start(&socket, UNRECORDED_ONCE) == ("already-succeeded".into(), unrecorded, run)
    });
    let log = service.log.clone();
    assert!(service.stop(libc::SIGTERM).success());
    let repeated = effect(UNRECORDED_ONCE, unrecorded, run);
    assert_eq!(
        home.effects(),
        [retried.as_str(), repeated.as_str(), repeated.as_str()]
    );
    // Each failure is logged exactly once; no other run was reported.
    let log = fs::read_to_string(log).unwrap();
    let runs: Vec<&str> = log.lines().filter(|line| line.contains("run_")).collect();
    assert_eq!(runs, [rotated.as_str(), kept.as_str()]);
    let aborted: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("dispatch failed"))
        .collect();
    assert_eq!(aborted, [listing]);
    assert!(log.ends_with("hex-server: stopped\n"), "{log}");
}

/// A terminal failure that cannot be recorded stops the pass with one diagnostic naming both
/// the effect's cause and the store's; the next pass performs the same run again and records
/// the failure.
fn an_unrecorded_terminal_failure_is_logged_and_replayed_under_the_same_run() {
    let mut home = Home::new();
    let socket = home.socket();
    let service = home.start(None);
    fs::write(
        refusal(&home.path("effects.log")),
        format!("rejected {SECRET}"),
    )
    .unwrap();
    let (_, operation, run) = start(&socket, UNRECORDED_FAILURE);
    let kept = format!(
        "hex-server: {run} failed, and stays pending under the same run: effect failed: request \
         rejected; cannot record the failure: disk full"
    );
    wait_until("the unrecorded failure is logged", || {
        service.output().contains(&kept)
    });
    // A later start wakes the worker (a left-over wake-up may have already): the same run
    // fails again, and this time it is recorded.
    start(&socket, "alpha");
    let listed = format!(
        "{run} {UNRECORDED_FAILURE} ({operation}): request rejected; correct its cause, then \
         retry the run\n"
    );
    wait_until("the replayed failure is recorded", || {
        hex_cli(&socket, &["failed"]).stdout == listed
    });
    let log = service.log.clone();
    assert!(service.stop(libc::SIGTERM).success());
    let log = fs::read_to_string(log).unwrap();
    assert!(!log.contains(SECRET), "{log}");
    let runs: Vec<&str> = log.lines().filter(|line| line.contains("run_")).collect();
    assert_eq!(
        runs,
        [
            kept,
            format!("hex-server: {run} failed: request rejected; it stays failed until retried"),
        ]
    );
}

/// The real `hex-cli`, built beside `hex-server` by `cargo test --workspace`.
fn hex_cli(socket: &Path, args: &[&str]) -> Client {
    let path = Path::new(env!("CARGO_BIN_EXE_hex-server")).with_file_name("hex-cli");
    assert!(
        path.exists(),
        "{} missing: run `cargo test --workspace`",
        path.display()
    );
    let child = Command::new(path)
        .arg("--socket")
        .arg(socket)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = Service {
        child: Some(child),
        log: PathBuf::new(),
    }
    .wait_bounded();
    let client = Client {
        code: output.status.code(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    };
    assert!(!format!("{client:?}").contains(SECRET), "{client:?}");
    client
}

fn shown(stdout: String) -> Client {
    Client {
        code: Some(0),
        stdout,
        stderr: String::new(),
    }
}

fn refusal_shown(stderr: &str) -> Client {
    Client {
        code: Some(1),
        stdout: String::new(),
        stderr: format!("hex-cli: {stderr}\n"),
    }
}

/// The run ID in `stdout` after `before`.
fn run_after(stdout: &str, before: &str) -> RunId {
    let rest = &stdout[stdout.find(before).unwrap() + before.len()..];
    rest[..RunId::PREFIX.len() + 37].parse().unwrap()
}

fn a_terminally_failed_run_is_inspected_and_retried_once_through_the_cli() {
    let mut home = Home::new();
    let socket = home.socket();
    let refusal = refusal(&home.path("effects.log"));
    let refuse = |cause: &str| fs::write(&refusal, format!("{cause} {SECRET}")).unwrap();
    let rejected = "request rejected; correct its cause, then retry the run";
    let unauthorized = "credentials refused; renew them, then retry the run";

    // First life: alpha succeeds; the refused operation's first run fails terminally and
    // stays failed.
    let service = home.start(None);
    refuse("rejected");
    let (_, alpha, alpha_run) = start(&socket, "alpha");
    let (_, operation, first) = start(&socket, REFUSED);
    let listed = format!("{first} {REFUSED} ({operation}): {rejected}\n");
    wait_until("the failed run is listed", || {
        hex_cli(&socket, &["failed"]).stdout == listed
    });
    let alpha_effect = effect("alpha", alpha, alpha_run);
    wait_until("alpha's effect", || {
        home.effects() == [alpha_effect.as_str()]
    });
    assert_eq!(
        start(&socket, REFUSED),
        ("already-failed".into(), operation, first)
    );
    assert_eq!(
        hex_cli(&socket, &["inspect", &first.to_string()]),
        shown(format!(
            "{first} {REFUSED} ({operation}): failed: {rejected}\n"
        ))
    );
    wait_until("alpha's success is recorded", || {
        hex_cli(&socket, &["inspect", &alpha_run.to_string()]).stdout
            == format!("{alpha_run} alpha ({alpha}): succeeded\n")
    });

    // Refusals: unknown, completed and malformed runs; nothing is dispatched for them.
    let unknown = RunId::generate().to_string();
    let v4 = "run_01890a5d-ac96-474b-bcce-b302099a8057";
    for (args, want) in [
        (["inspect", unknown.as_str()], "no such run"),
        (["retry", unknown.as_str()], "no such run"),
        (["retry", v4], "not a run ID"),
        (
            ["retry", &alpha_run.to_string()],
            "the run succeeded; there is nothing to retry",
        ),
    ] {
        assert_eq!(hex_cli(&socket, &args), refusal_shown(want), "{args:?}");
    }
    for args in [
        &["retry", "bogus"][..],
        &["retry"],
        &["failed", "--after", "x"],
    ] {
        let client = hex_cli(&socket, args);
        assert_eq!(
            (client.code, client.stdout.as_str()),
            (Some(2), ""),
            "{args:?}"
        );
    }

    // An uncertain delivery: the service commits a retry whose reply is never read. Sending
    // the same retry again finds that commit instead of retrying twice.
    refuse("unauthorized");
    let mut lost = UnixStream::connect(&socket).unwrap();
    lost.write_all(format!("retry {first}\n").as_bytes())
        .unwrap();
    let mut inspected = String::new();
    wait_until("the unanswered retry is committed", || {
        inspected = hex_cli(&socket, &["inspect", &first.to_string()]).stdout;
        inspected.contains("retried as ")
    });
    drop(lost);
    let second = run_after(&inspected, "retried as ");
    let receipt = shown(format!(
        "{first} was already retried as {second} ({operation}); nothing changed\n"
    ));
    assert_eq!(hex_cli(&socket, &["retry", &first.to_string()]), receipt);
    // The new run is dispatched by the running worker and fails again, for another cause.
    let listed = format!("{second} {REFUSED} ({operation}): {unauthorized}\n");
    wait_until("the second failed run is listed", || {
        hex_cli(&socket, &["failed"]).stdout == listed
    });
    assert_eq!(hex_cli(&socket, &["retry", &first.to_string()]), receipt);
    assert_eq!(
        hex_cli(&socket, &["inspect", &first.to_string()]),
        shown(format!(
            "{first} {REFUSED} ({operation}): failed: request rejected; retried as {second}\n"
        ))
    );
    let mut logs = vec![service.log.clone()];
    let status = service.stop(libc::SIGKILL);
    assert_eq!(status.signal(), Some(libc::SIGKILL), "{status}");

    // Second life: the earlier request still finds its retry. The worker pauses after bravo's
    // success, so the retry of the second failed run is accepted but not dispatched.
    let service = home.start(Some("bravo"));
    assert_eq!(hex_cli(&socket, &["retry", &first.to_string()]), receipt);
    let (_, bravo, bravo_run) = start(&socket, "bravo");
    let paused = paused(&home.path("effects.log"));
    wait_until("bravo's success is recorded", || paused.exists());
    fs::remove_file(&refusal).unwrap();
    let retried = hex_cli(&socket, &["retry", &second.to_string()]);
    let third = run_after(&retried.stdout, "retried as ");
    assert_eq!(
        retried,
        shown(format!("{second} is retried as {third} ({operation})\n"))
    );
    assert_eq!(
        hex_cli(&socket, &["inspect", &third.to_string()]),
        shown(format!("{third} {REFUSED} ({operation}): pending\n"))
    );
    assert_eq!(
        hex_cli(&socket, &["retry", &third.to_string()]),
        refusal_shown("the run is still pending; only a failed run can be retried")
    );
    assert_eq!(
        hex_cli(&socket, &["failed"]),
        shown("no failed runs\n".into())
    );
    logs.push(service.log.clone());
    service.stop(libc::SIGKILL);
    let bravo_effect = effect("bravo", bravo, bravo_run);
    assert_eq!(
        home.effects(),
        [alpha_effect.as_str(), bravo_effect.as_str()]
    );

    // Third life: the committed retry is dispatched on recovery and succeeds; earlier successes
    // are not repeated, and every retry request still finds its own new run.
    let service = home.start(None);
    let third_effect = effect(REFUSED, operation, third);
    let all = [
        alpha_effect.as_str(),
        bravo_effect.as_str(),
        third_effect.as_str(),
    ];
    wait_until("the retried run's success is recorded", || {
        hex_cli(&socket, &["inspect", &third.to_string()]).stdout
            == format!("{third} {REFUSED} ({operation}): succeeded\n")
    });
    assert_eq!(hex_cli(&socket, &["retry", &first.to_string()]), receipt);
    assert_eq!(
        hex_cli(&socket, &["retry", &second.to_string()]),
        shown(format!(
            "{second} was already retried as {third} ({operation}); nothing changed\n"
        ))
    );
    logs.push(service.log.clone());
    assert!(service.stop(libc::SIGTERM).success());
    assert_eq!(home.effects(), all);

    // The service logged each terminal failure once, by its cause only.
    let log: String = logs
        .iter()
        .map(|log| fs::read_to_string(log).unwrap())
        .collect();
    assert!(!log.contains(SECRET), "{log}");
    let failures: Vec<&str> = log.lines().filter(|line| line.contains("run_")).collect();
    assert_eq!(
        failures,
        [
            format!("hex-server: {first} failed: request rejected; it stays failed until retried"),
            format!(
                "hex-server: {second} failed: credentials refused; it stays failed until retried"
            ),
        ]
    );
}

/// One more failed run than a page holds: `hex-cli failed` prints a continuation, and running
/// it lists the rest, each run once, without another.
fn the_printed_continuation_lists_the_remaining_failed_runs() {
    let mut home = Home::new();
    let socket = home.socket();
    let service = home.start(None);
    fs::write(refusal(&home.path("effects.log")), "rejected").unwrap();
    let mut runs: Vec<(RunId, String)> = (0..=FAILED_PAGE)
        .map(|i| {
            let name = format!("{REFUSED}-{i:02}");
            let (_, operation, run) = start(&socket, &name);
            let line = format!(
                "{run} {name} ({operation}): request rejected; correct its cause, then retry the \
                 run\n"
            );
            (run, line)
        })
        .collect();
    wait_until("every run fails", || {
        service
            .output()
            .matches("stays failed until retried")
            .count()
            == runs.len()
    });
    // The service lists runs in stored byte order.
    runs.sort_by_key(|(run, _)| run.to_bytes());
    let lines: Vec<&str> = runs.iter().map(|(_, line)| line.as_str()).collect();
    let (first, rest) = lines.split_at(FAILED_PAGE);

    let page = hex_cli(&socket, &["failed"]);
    let hint = format!(
        "more failed runs follow: `failed --after {}`\n",
        runs[FAILED_PAGE - 1].0
    );
    assert_eq!(page, shown(format!("{}{hint}", first.concat())));
    // Follow the printed instruction itself.
    let printed = page.stdout.lines().last().unwrap();
    let next: Vec<&str> = printed.split('`').nth(1).unwrap().split(' ').collect();
    assert_eq!(hex_cli(&socket, &next), shown(rest.concat()));
    assert!(service.stop(libc::SIGTERM).success());
}

/// Recovery requests the CLI never sends, and every cause of `error unavailable` (store
/// failures while listing, inspecting and retrying, and a stopped dispatcher after a retry),
/// over the real socket: each gets a fixed reply; only the service log names the typed cause,
/// once per failed request.
fn malformed_recovery_requests_and_store_failures_get_fixed_replies() {
    let mut home = Home::new();
    let socket = home.socket();
    let service = home.start(None);
    let effects = home.path("effects.log");
    fs::write(refusal(&effects), format!("rejected {SECRET}")).unwrap();
    let (_, operation, run) = start(&socket, UNRETRYABLE);
    let failed = format!("run {run} {operation} {UNRETRYABLE} failed rejected\n");
    wait_until("the run fails", || {
        request(&socket, &format!("inspect {run}")) == failed
    });

    let mut malformed: Vec<Vec<u8>> = [
        "retry".to_owned(),
        "inspect".into(),
        "retry ".into(),
        format!("inspect {run} "),
        format!("retry {run} "),
        "failed bogus".into(),
        format!("failed {operation}"),
    ]
    .map(|line| format!("{line}\n").into_bytes())
    .into();
    malformed.push(b"retry run_\xff\xfe\n".to_vec());
    for line in malformed {
        assert_eq!(
            exchange(&socket, &line).unwrap(),
            "error invalid-run\n",
            "{:?}",
            String::from_utf8_lossy(&line)
        );
    }

    // The store refuses the retry: it is rolled back, and the CLI says a repeat finds out.
    assert_eq!(
        request(&socket, &format!("retry {run}")),
        "error unavailable\n"
    );
    assert_eq!(
        hex_cli(&socket, &["retry", &run.to_string()]),
        Client {
            code: Some(1),
            stdout: String::new(),
            stderr: "hex-cli: the service could not answer; its log names the cause\n\
                     hex-cli: the retry may have been accepted; repeat the same command to find \
                     out: it never retries a run twice\n"
                .into(),
        }
    );
    assert_eq!(
        hex_cli(&socket, &["inspect", &run.to_string()]),
        shown(format!(
            "{run} {UNRETRYABLE} ({operation}): failed: request rejected; correct its cause, \
             then retry the run\n"
        ))
    );
    assert_eq!(
        hex_cli(&socket, &["failed"]),
        shown(format!(
            "{run} {UNRETRYABLE} ({operation}): request rejected; correct its cause, then retry \
             the run\n"
        ))
    );

    // The store fails to read the failed runs, then the run.
    for line in ["failed".to_owned(), format!("inspect {run}")] {
        fs::write(fail_read(&effects), "").unwrap();
        assert_eq!(request(&socket, &line), "error unavailable\n", "{line}");
        assert!(!fail_read(&effects).exists(), "{line}");
    }

    // The worker stops (its thread panics). A retry still commits, but both it and its repeat
    // report that nothing dispatches the new run.
    let (_, refused, refused_run) = start(&socket, REFUSED);
    wait_until("the refused run fails", || {
        request(&socket, &format!("inspect {refused_run}")).ends_with(" failed rejected\n")
    });
    fs::write(effects.with_extension("panic"), "").unwrap();
    // A start wakes the worker, which panics; once it is gone, a start says so.
    wait_until("the worker is gone", || {
        cli(&[socket.to_str().unwrap(), "start", "crash"]).stdout == "error unavailable\n"
    });
    assert_eq!(
        request(&socket, &format!("retry {refused_run}")),
        "error unavailable\n"
    );
    assert_eq!(
        hex_cli(&socket, &["retry", &refused_run.to_string()]),
        Client {
            code: Some(1),
            stdout: String::new(),
            stderr: "hex-cli: the service could not answer; its log names the cause\n\
                     hex-cli: the retry may have been accepted; repeat the same command to find \
                     out: it never retries a run twice\n"
                .into(),
        }
    );
    let next = run_after(
        &hex_cli(&socket, &["inspect", &refused_run.to_string()]).stdout,
        "retried as ",
    );
    let log = service.log.clone();
    service.stop(libc::SIGKILL);

    let log = fs::read_to_string(log).unwrap();
    assert!(!log.contains(MARKER) && !log.contains(SECRET), "{log}");
    let failures: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("recovery request failed"))
        .collect();
    let retry_refused = "hex-server: recovery request failed: cannot retry the failed run: \
                         refused by a schema rule";
    let not_dispatching = format!(
        "hex-server: recovery request failed: {refused} is accepted, but the dispatcher \
         stopped; it runs after a restart"
    );
    assert_eq!(
        failures,
        [
            retry_refused,
            retry_refused,
            "hex-server: recovery request failed: cannot list failed runs: I/O error",
            "hex-server: recovery request failed: cannot inspect the run: I/O error",
            &not_dispatching,
            &not_dispatching,
        ]
    );

    // After a restart, the repeat returns the original receipt, and the new run is dispatched.
    fs::remove_file(refusal(&effects)).unwrap();
    let service = home.start(None);
    assert_eq!(
        hex_cli(&socket, &["retry", &refused_run.to_string()]),
        shown(format!(
            "{refused_run} was already retried as {next} ({refused}); nothing changed\n"
        ))
    );
    wait_until("the new run succeeds", || {
        hex_cli(&socket, &["inspect", &next.to_string()]).stdout
            == format!("{next} {REFUSED} ({refused}): succeeded\n")
    });
    let log = service.log.clone();
    assert!(service.stop(libc::SIGTERM).success());
    assert!(
        !fs::read_to_string(log)
            .unwrap()
            .contains("recovery request failed")
    );
    let effects = home.effects();
    let crash = OperationId::derive(&OperationName::parse("crash").unwrap());
    assert_eq!(effects.len(), 2, "{effects:?}");
    assert!(
        effects.contains(&effect(REFUSED, refused, next)),
        "{effects:?}"
    );
    assert!(
        effects
            .iter()
            .any(|e| e.starts_with(&format!("crash {crash} "))),
        "{effects:?}"
    );
}
