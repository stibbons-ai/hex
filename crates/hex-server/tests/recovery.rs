//! Kill-and-recover walkthrough over real processes, a real control socket and a real SQLite
//! file in an isolated temporary directory.
//!
//! The production `hex-server` composes no operations, so it cannot start any (see
//! walkthrough.rs). This test binary composes the same service (`hex_server::run`) with the
//! SQLite ledger and a verification effect, and runs itself as that service: an effect that
//! appends to a file, and that can be told to block one operation after acceptance and before
//! its effect, so the service can be killed exactly there. The test acts as the CLI over the
//! socket. Verification-only by construction: it exists only in this test target.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Output, Stdio};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use hex_adapters::clock::SystemClock;
use hex_adapters::ledger::SqliteLedger;
use hex_application::{PendingRun, Perform, PerformFailed};
use hex_domain::{OperationId, RunId};
use hex_server::Operations;
use tempfile::TempDir;

const SERVE: &str = "--verification-server";
const BOUND: Duration = Duration::from_secs(10);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some(SERVE) {
        return serve(&args[1..]);
    }
    kill_between_acceptance_and_effect_then_recover_only_the_pending_operation();
    println!("recovery walkthrough: ok");
    ExitCode::SUCCESS
}

/// Appends `<name> <operation> <run>` per effect. Blocks the operation named `hold` before
/// its effect, after announcing it in `<effects>.holding`, until the process is killed.
struct EffectsFile {
    path: PathBuf,
    hold: Option<String>,
}

impl Perform for EffectsFile {
    fn perform(&self, run: &PendingRun) -> Result<(), PerformFailed> {
        if self.hold.as_deref() == Some(run.name.as_str()) {
            fs::write(holding(&self.path), run.run.to_string())
                .map_err(|e| PerformFailed(e.into()))?;
            loop {
                thread::park();
            }
        }
        let append = || {
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            writeln!(file, "{} {} {}", run.name, run.operation, run.run)?;
            file.sync_all()
        };
        append().map_err(|e| PerformFailed(e.into()))
    }
}

fn holding(effects: &Path) -> PathBuf {
    effects.with_extension("holding")
}

/// `--verification-server <config> <state> <effects> [hold]`
fn serve(args: &[String]) -> ExitCode {
    let [config, state, effects, hold @ ..] = args else {
        eprintln!("usage: {SERVE} <config> <state> <effects> [hold]");
        return ExitCode::from(2);
    };
    let ledger = match SqliteLedger::open(Path::new(state)) {
        Ok(ledger) => ledger,
        Err(e) => {
            eprintln!("verification server: state: {e}");
            return ExitCode::FAILURE;
        }
    };
    let perform = EffectsFile {
        path: effects.into(),
        hold: hold.first().cloned(),
    };
    hex_server::run(
        Path::new(config),
        Some(Operations {
            ledger: &ledger,
            perform: &perform,
            clock: &SystemClock,
        }),
    )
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
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => panic!("{e}"),
        }
    }

    /// Starts the verification service and waits until it answers.
    fn start(&mut self, hold: Option<&str>) -> Service {
        self.starts += 1;
        let log = self.path(&format!("service-{}.log", self.starts));
        let child = Command::new(std::env::current_exe().unwrap())
            .arg(SERVE)
            .args([
                self.path("hex.toml"),
                self.path("state.sqlite"),
                self.path("effects.log"),
            ])
            .args(hold)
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

/// A running service, killed if the test fails first.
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
                "service did not exit: {}",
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

/// One request line, one bounded reply line.
fn request(socket: &Path, line: &str) -> String {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(format!("{line}\n").as_bytes()).unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    reply
}

/// Starts `name`; returns the outcome and the decoded, validated identities.
fn start(socket: &Path, name: &str) -> (String, OperationId, RunId) {
    let reply = request(socket, &format!("start {name}"));
    let fields: Vec<&str> = reply.trim_end_matches('\n').split(' ').collect();
    let ["started", outcome, operation, run] = fields[..] else {
        panic!("unexpected reply to start {name}: {reply:?}");
    };
    (
        outcome.to_owned(),
        operation.parse().unwrap(),
        run.parse().unwrap(),
    )
}

fn effect(name: &str, operation: OperationId, run: RunId) -> String {
    format!("{name} {operation} {run}")
}

fn kill_between_acceptance_and_effect_then_recover_only_the_pending_operation() {
    let mut home = Home::new();
    let socket = home.socket();

    // First life: alpha succeeds; bravo is accepted, then blocks before its effect.
    let service = home.start(Some("bravo"));
    let (outcome, alpha, alpha_run) = start(&socket, "alpha");
    assert_eq!(outcome, "accepted");
    let alpha_effect = effect("alpha", alpha, alpha_run);
    wait_until("alpha's effect", || {
        home.effects() == [alpha_effect.as_str()]
    });

    let (outcome, bravo, bravo_run) = start(&socket, "bravo");
    assert_eq!(outcome, "accepted");
    wait_until("bravo is held before its effect", || {
        holding(&home.path("effects.log")).exists()
    });
    assert_eq!(
        fs::read_to_string(holding(&home.path("effects.log"))).unwrap(),
        bravo_run.to_string()
    );
    assert_eq!(
        start(&socket, "bravo"),
        ("already-pending".into(), bravo, bravo_run)
    );
    assert_eq!(
        start(&socket, "alpha"),
        ("already-succeeded".into(), alpha, alpha_run)
    );
    assert_eq!(request(&socket, "start Bravo"), "error invalid-name\n");
    assert_eq!(
        home.effects(),
        [alpha_effect.as_str()],
        "bravo's effect ran"
    );

    // Killed after bravo's acceptance committed and before its effect.
    let status = service.stop(libc::SIGKILL);
    assert_eq!(status.signal(), Some(libc::SIGKILL), "{status}");

    // Second life, same state, nothing resubmitted: only bravo is dispatched, under the run it
    // was accepted with; alpha's recorded success is not repeated.
    let service = home.start(None);
    let bravo_effect = effect("bravo", bravo, bravo_run);
    wait_until("bravo's recovered effect", || home.effects().len() == 2);
    assert_eq!(
        home.effects(),
        [alpha_effect.as_str(), bravo_effect.as_str()]
    );
    for (name, operation, run) in [("alpha", alpha, alpha_run), ("bravo", bravo, bravo_run)] {
        assert_eq!(
            start(&socket, name),
            ("already-succeeded".into(), operation, run)
        );
    }
    // A graceful stop waits for the dispatcher, so every pass the starts woke has finished.
    assert!(service.stop(libc::SIGTERM).success());
    assert_eq!(
        home.effects(),
        [alpha_effect.as_str(), bravo_effect.as_str()]
    );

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
    assert_eq!(
        home.effects(),
        [alpha_effect.as_str(), bravo_effect.as_str()]
    );
}
