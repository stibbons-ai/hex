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
//!   recording the first success of [`UNRECORDED_ONCE`].
//! - `--verification-client`: a CLI that sends one `start <name>` over the control socket,
//!   bounded, and reports the reply by output and exit code. Every start goes through it.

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
    LedgerError, OperationLedger, PendingRun, Perform, PerformFailed, Registration, StorageCause,
};
use hex_domain::{
    OperationAccepted, OperationId, OperationName, OperationRetried, OperationSucceeded, RunId,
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
    println!("recovery walkthrough: ok");
    ExitCode::SUCCESS
}

/// Appends `<name> <operation> <run>` per effect, except the first of [`FAIL_EFFECT_ONCE`].
struct EffectsFile {
    path: PathBuf,
    failed: AtomicBool,
}

impl Perform for EffectsFile {
    fn perform(&self, run: &PendingRun) -> Result<(), PerformFailed> {
        if run.name.as_str() == FAIL_EFFECT_ONCE && !self.failed.swap(true, Ordering::Relaxed) {
            return Err(PerformFailed("verification effect refused".into()));
        }
        let append = || {
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            file.write_all(format!("{} {} {}\n", run.name, run.operation, run.run).as_bytes())?;
            file.sync_all()
        };
        append().map_err(|e| PerformFailed(e.into()))
    }
}

/// The SQLite ledger, plus the verification hooks described in the module docs.
struct VerificationLedger {
    inner: SqliteLedger,
    /// Pause after recording this operation's success, announcing its run in `paused`.
    pause: Option<OperationId>,
    paused: PathBuf,
    unrecorded: AtomicBool,
    /// Refuse the next listing.
    fail_listing: AtomicBool,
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

/// Opens the ledger at `path` after adding the schema rule refusing [`FAIL_STORAGE`].
fn open_state(path: &Path) -> Result<SqliteLedger, Box<dyn std::error::Error>> {
    drop(SqliteLedger::open(path)?);
    rusqlite::Connection::open(path)?.execute_batch(&format!(
        "CREATE TRIGGER IF NOT EXISTS verification_refuse BEFORE INSERT ON operations
         WHEN NEW.name = '{FAIL_STORAGE}' BEGIN SELECT RAISE(ABORT, '{MARKER}'); END;"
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
        fail_listing: AtomicBool::new(fail_listing),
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
    match exchange(Path::new(socket), &format!("start {name}\n")) {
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
fn exchange(socket: &Path, request: &str) -> io::Result<String> {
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
    stream.write_all(request.as_bytes())?;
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
    exchange(socket, &format!("{line}\n")).unwrap()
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
    let rotated = format!(
        "hex-server: {failed_run} failed, pending under a new run: effect failed: verification \
         effect refused"
    );
    wait_until("the failed effect is logged", || {
        service.output().contains(&rotated)
    });
    let (outcome, operation, retry_run) = start(&socket, FAIL_EFFECT_ONCE);
    assert_eq!((outcome.as_str(), operation), ("already-pending", failing));
    assert_ne!(retry_run, failed_run);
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
