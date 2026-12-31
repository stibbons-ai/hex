//! Operator walkthrough over real processes: the built `hex-server` and `hex-cli` binaries, a
//! real Unix socket and isolated temporary directories. Needs both binaries, so run it with
//! `cargo test --workspace` (which builds `hex-cli` too).

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use tempfile::TempDir;

const SERVER: &str = env!("CARGO_BIN_EXE_hex-server");
const SECRET: &str = "SENTINEL-9f3e-do-not-log";

fn cli_binary() -> PathBuf {
    let path = Path::new(SERVER).with_file_name("hex-cli");
    assert!(
        path.exists(),
        "{} missing: run `cargo test --workspace`",
        path.display()
    );
    path
}

/// A temporary directory under `/tmp`, which every account can traverse, unlike macOS's
/// per-user `$TMPDIR`; the distinct-user test needs that.
fn temp_dir(prefix: &str) -> TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .unwrap()
}

/// An isolated service home: a private socket directory and a settings file.
struct Home {
    dir: TempDir,
}

impl Home {
    fn new() -> Self {
        let dir = temp_dir("hex");
        fs::create_dir(dir.path().join("run")).unwrap();
        fs::set_permissions(dir.path().join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        let home = Self { dir };
        home.write_config(format!("socket = \"{}\"\n", home.socket().display()));
        home
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("run/hex.sock")
    }

    fn marker(&self) -> PathBuf {
        self.dir.path().join("run/hex.sock.bound")
    }

    fn config(&self) -> PathBuf {
        self.dir.path().join("hex.toml")
    }

    fn write_config(&self, text: impl AsRef<[u8]>) {
        fs::write(self.config(), text).unwrap();
    }

    fn spawn(&self) -> Child {
        Command::new(SERVER)
            .arg("--config")
            .arg(self.config())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// Runs the server to completion, for startups expected to fail.
    fn run_failing(&self) -> String {
        let out = run_bounded(self.spawn());
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        String::from_utf8(out.stderr).unwrap()
    }

    fn status(&self) -> Output {
        Command::new(cli_binary())
            .arg("--socket")
            .arg(self.socket())
            .arg("status")
            .output()
            .unwrap()
    }

    /// Starts the service and waits until the CLI reports it running.
    fn start(&self) -> Running {
        let child = Running(Some(self.spawn()));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.status().status.success() {
            assert!(Instant::now() < deadline, "service did not come up");
            sleep(Duration::from_millis(20));
        }
        child
    }
}

/// A started service, killed if a failing test leaves it running.
struct Running(Option<Child>);

impl Running {
    fn signal(&self, signal: libc::c_int) {
        let pid = self.0.as_ref().unwrap().id() as libc::pid_t;
        // SAFETY: plain kill(2) on our own child's pid.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    }

    fn wait(mut self) -> Output {
        run_bounded(self.0.take().unwrap())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Waits for `child` to exit, at most 10 s.
fn run_bounded(mut child: Child) -> Output {
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("process did not exit within 10 s");
        }
        sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

fn exchange(socket: &Path, request: &[u8]) -> String {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(request).unwrap();
    let mut reply = String::new();
    let _ = stream.read_to_string(&mut reply);
    reply
}

#[test]
fn status_round_trip_shutdown_and_restart() {
    let home = Home::new();

    let down = home.status();
    assert_eq!(down.status.code(), Some(1));
    assert!(
        text(&down.stderr).contains("hex is not running"),
        "{down:?}"
    );

    let server = home.start();
    let up = home.status();
    assert!(
        text(&up.stdout).starts_with("hex is running (uptime "),
        "{up:?}"
    );
    let mode = fs::symlink_metadata(home.socket())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "socket mode {mode:o}");

    // A stalled client holding a connection neither blocks others nor graceful shutdown.
    let stalled = UnixStream::connect(home.socket()).unwrap();
    assert!(home.status().status.success());
    assert_eq!(
        exchange(&home.socket(), b"version\n"),
        "error unknown-request\n"
    );
    // The production service composes no operations: starting one is not a command, and
    // recovery says it is unavailable.
    assert_eq!(
        exchange(&home.socket(), b"start alpha\n"),
        "error unknown-request\n"
    );
    assert_eq!(
        exchange(&home.socket(), b"failed\n"),
        "error operations-unavailable\n"
    );
    let failed = Command::new(cli_binary())
        .arg("--socket")
        .arg(home.socket())
        .arg("failed")
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    assert_eq!(
        text(&failed.stderr),
        "hex-cli: this hex service runs no operations; nothing to recover\n"
    );
    assert_eq!(
        exchange(&home.socket(), &[b'x'; 200]),
        "error request-too-long\n"
    );

    let started = Instant::now();
    server.signal(libc::SIGTERM);
    let out = server.wait();
    assert!(out.status.success(), "{out:?}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    let log = text(&out.stderr);
    assert!(log.contains("serving status on"), "{log}");
    assert!(log.contains("no complete request within"), "{log}");
    assert!(log.ends_with("hex-server: stopped\n"), "{log}");
    drop(stalled);
    assert!(!home.socket().exists(), "socket left after shutdown");
    assert_eq!(home.status().status.code(), Some(1));

    let server = home.start();
    server.signal(libc::SIGINT);
    assert!(server.wait().status.success());
    assert!(!home.socket().exists() && !home.marker().exists());
}

/// Peer bytes never reach the service's diagnostics, and the 2 s request deadline is total,
/// not per read: a client trickling a byte every 0.5 s is dropped and cannot delay shutdown.
#[test]
fn peer_content_is_never_logged_and_tricklers_are_bounded() {
    let home = Home::new();
    let server = home.start();

    let connecting = Instant::now();
    let trickler = UnixStream::connect(home.socket()).unwrap();
    let connected = Instant::now();
    let mut writer = trickler.try_clone().unwrap();
    let writing = thread::spawn(move || {
        // Never a newline; keeps going well past every bound unless the service hangs up.
        for &byte in SECRET.as_bytes().iter().cycle().take(30) {
            if writer.write_all(&[byte]).is_err() {
                return;
            }
            sleep(Duration::from_millis(500));
        }
    });

    // Connections are accepted in order, so these replies prove the trickler was accepted.
    assert_eq!(
        exchange(&home.socket(), format!("{SECRET}\n").as_bytes()),
        "error unknown-request\n"
    );
    let too_long = format!("{SECRET}{}\n", "x".repeat(100));
    assert_eq!(
        exchange(&home.socket(), too_long.as_bytes()),
        "error request-too-long\n"
    );

    // Shut down while the trickler is mid-request.
    sleep(Duration::from_millis(600));
    let signalled = Instant::now();
    server.signal(libc::SIGTERM);

    let mut reader = trickler;
    reader
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut rest = Vec::new();
    // Linux can reset the connection when the service drops a socket with unread bytes.
    match reader.read_to_end(&mut rest) {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::ConnectionReset => {}
        Err(e) => panic!("service kept the trickling connection open: {e:?}"),
    }
    assert!(rest.is_empty(), "{rest:?}");
    let closed = Instant::now();
    let since_connecting = closed.duration_since(connecting);
    let since_connected = closed.duration_since(connected);
    assert!(
        since_connecting >= Duration::from_millis(1500),
        "closed too early after {since_connecting:?}"
    );
    assert!(
        since_connected < Duration::from_secs(3),
        "closed after {since_connected:?}"
    );

    let out = server.wait();
    let stopped = signalled.elapsed();
    assert!(out.status.success(), "{out:?}");
    assert!(
        stopped < Duration::from_secs(5),
        "stopped after {stopped:?}"
    );
    writing.join().unwrap();

    let log = text(&out.stderr);
    assert!(log.contains("no complete request within"), "{log}");
    assert!(!log.contains(SECRET), "leaked: {log}");
    assert!(!text(&out.stdout).contains(SECRET), "{out:?}");
}

#[test]
fn at_most_eight_connections_at_once() {
    let home = Home::new();
    let server = home.start();

    // Eight silent clients occupy every slot until the service drops them after 2 s.
    let stalled: Vec<UnixStream> = (0..8)
        .map(|_| UnixStream::connect(home.socket()).unwrap())
        .collect();
    let refused = home.status();
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(
        text(&refused.stderr).contains("without answering"),
        "{refused:?}"
    );

    // Slots free up again once the stalled requests time out.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !home.status().status.success() {
        assert!(Instant::now() < deadline, "service did not recover");
        sleep(Duration::from_millis(100));
    }
    drop(stalled);

    server.signal(libc::SIGTERM);
    let out = server.wait();
    assert!(out.status.success(), "{out:?}");
    assert!(
        text(&out.stderr).contains("control connection refused: 8 busy"),
        "{out:?}"
    );
}

#[test]
fn survives_a_closed_stderr() {
    let home = Home::new();
    let mut server = home.start();
    // Nobody reads the log any more, e.g. `hex-server 2>&1 | tee log` after tee exited.
    drop(server.0.as_mut().unwrap().stderr.take());

    // Each closed connection is logged; more of them than there are slots.
    for _ in 0..12 {
        drop(UnixStream::connect(home.socket()).unwrap());
    }
    // Handlers may briefly fill every slot; once they finish, status answers again.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !home.status().status.success() {
        assert!(Instant::now() < deadline, "service stopped answering");
        sleep(Duration::from_millis(100));
    }

    server.signal(libc::SIGTERM);
    let out = server.wait();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(!home.socket().exists());
}

#[test]
fn one_service_per_socket_and_crash_recovery() {
    let home = Home::new();
    let first = home.start();

    let err = home.run_failing();
    assert!(
        err.contains("another hex service is already using it"),
        "{err}"
    );
    assert!(
        home.status().status.success(),
        "competing start broke the live service"
    );

    // A crash leaves the socket and its `.bound` link behind; the next start replaces them.
    first.signal(libc::SIGKILL);
    first.wait();
    assert!(home.socket().exists() && home.marker().exists());
    assert_eq!(home.status().status.code(), Some(1));
    let second = home.start();
    second.signal(libc::SIGTERM);
    assert!(second.wait().status.success());
}

fn inode(path: &Path) -> u64 {
    fs::symlink_metadata(path).unwrap().ino()
}

#[test]
fn never_replaces_what_is_not_its_socket() {
    let home = Home::new();
    fs::write(home.socket(), SECRET).unwrap();
    let err = home.run_failing();
    assert!(err.contains("refusing to replace it"), "{err}");
    assert!(!err.contains(SECRET), "{err}");
    assert_eq!(fs::read_to_string(home.socket()).unwrap(), SECRET);
    fs::remove_file(home.socket()).unwrap();

    // A foreign listener whose backlog is full: startup neither hangs nor takes the path.
    let foreign = UnixListener::bind(home.socket()).unwrap();
    // SAFETY: re-listens on a valid listening socket with a backlog of 1 (macOS reads 0 as 128).
    assert_eq!(unsafe { libc::listen(foreign.as_raw_fd(), 1) }, 0);
    // Never accepted. Once the backlog is full, further connects block (Linux) or are refused
    // (macOS); blocked ones end when the listener closes.
    let fillers: Vec<_> = (0..4)
        .map(|_| {
            let socket = home.socket();
            thread::spawn(move || UnixStream::connect(socket))
        })
        .collect();
    sleep(Duration::from_millis(200));
    assert!(
        fillers.iter().any(|f| !f.is_finished()) || UnixStream::connect(home.socket()).is_err(),
        "backlog not full"
    );
    let ino = inode(&home.socket());
    let err = home.run_failing();
    assert!(err.contains("refusing to replace it"), "{err}");
    assert_eq!(inode(&home.socket()), ino, "foreign socket replaced");
    foreign.set_nonblocking(true).unwrap();
    assert!(foreign.accept().is_ok(), "foreign listener disturbed");
    drop(foreign);
    drop(fillers);

    // A socket nobody listens on is not proof it was ours: without a matching `.bound`, it stays.
    let err = home.run_failing();
    assert!(err.contains("refusing to replace it"), "{err}");
    assert_eq!(inode(&home.socket()), ino);
    fs::hard_link(home.socket(), home.dir.path().join("other")).unwrap();
    fs::remove_file(home.socket()).unwrap();
    fs::write(home.socket(), SECRET).unwrap();
    fs::hard_link(home.dir.path().join("other"), home.marker()).unwrap();
    let err = home.run_failing();
    assert!(err.contains("refusing to replace it"), "{err}");
    assert_eq!(fs::read_to_string(home.socket()).unwrap(), SECRET);
    // Same for a live socket: a crash leftover's `.bound` does not let it go.
    fs::remove_file(home.socket()).unwrap();
    let foreign = UnixListener::bind(home.socket()).unwrap();
    let ino = inode(&home.socket());
    let err = home.run_failing();
    assert!(err.contains("refusing to replace it"), "{err}");
    assert_eq!(inode(&home.socket()), ino, "foreign socket replaced");
    assert!(
        UnixStream::connect(home.socket()).is_ok(),
        "foreign socket gone"
    );
    drop(foreign);

    // A `.bound` link without its socket is not removed either.
    fs::remove_file(home.socket()).unwrap();
    let err = home.run_failing();
    assert!(err.contains("exists without the socket it marks"), "{err}");
    assert!(home.marker().exists());
    fs::remove_file(home.marker()).unwrap();
    home.start();
}

#[test]
fn shutdown_leaves_a_socket_that_replaced_its_own() {
    let home = Home::new();
    let server = home.start();
    fs::remove_file(home.socket()).unwrap();
    let foreign = UnixListener::bind(home.socket()).unwrap();
    let ino = inode(&home.socket());

    server.signal(libc::SIGTERM);
    assert!(server.wait().status.success());
    assert_eq!(
        inode(&home.socket()),
        ino,
        "shutdown removed the foreign socket"
    );
    assert!(UnixStream::connect(home.socket()).is_ok());
    assert!(!home.marker().exists(), "its own `.bound` left behind");

    let err = home.run_failing();
    assert!(err.contains("refusing to replace it"), "{err}");
    drop(foreign);
}

#[test]
fn invalid_configuration_fails_before_serving_without_leaking_it() {
    let home = Home::new();
    let socket = home.socket();
    for (config, cause) in [
        (
            format!("socket = \"{}\"\n{SECRET} = [", socket.display()),
            "invalid TOML at line 2",
        ),
        (
            format!("socket = \"{}\"\ntoken = \"{SECRET}\"\n", socket.display()),
            "unknown setting",
        ),
        (
            format!("token = \"{SECRET}\"\n"),
            "missing setting `socket`",
        ),
        (
            format!("socket = \"{SECRET}/hex.sock\"\n"),
            "must be an absolute path",
        ),
    ] {
        home.write_config(&config);
        let err = home.run_failing();
        assert!(err.contains(cause), "{err}");
        assert!(!err.contains(SECRET), "leaked: {err}");
        assert!(!socket.exists());
    }

    // Size is checked before UTF-8: a valid `é` cut at the 65537-byte read limit is too large.
    let mut header = format!("socket = \"{}\"\n# {SECRET} ", socket.display());
    let max = 64 * 1024;
    if header.len() % 2 == 1 {
        header.push(' ');
    }
    let split = format!("{header}{}\n", "é".repeat(max / 2));
    assert!(!split.is_char_boundary(max + 1));
    for (config, cause) in [
        (split.into_bytes(), "larger than 65536 bytes"),
        ([header.as_bytes(), b"\xff\n"].concat(), "not valid UTF-8"),
    ] {
        home.write_config(&config);
        let err = home.run_failing();
        assert!(err.contains(cause), "{err}");
        assert!(!err.contains(SECRET), "leaked: {err}");
        assert!(!socket.exists());
    }

    let full = format!("{header}{}\n", "x".repeat(max - header.len() - 1));
    assert_eq!(full.len(), max);
    home.write_config(&full);
    let server = home.start();
    server.signal(libc::SIGTERM);
    assert!(server.wait().status.success());

    fs::remove_file(home.config()).unwrap();
    let err = home.run_failing();
    assert!(err.contains("cannot read: entity not found"), "{err}");

    let out = Command::new(SERVER).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn refuses_an_unsafe_or_missing_socket_directory() {
    let home = Home::new();
    let run = home.dir.path().join("run");
    for mode in [0o750, 0o705, 0o755] {
        fs::set_permissions(&run, fs::Permissions::from_mode(mode)).unwrap();
        let err = home.run_failing();
        assert!(
            err.contains("with no group or other access"),
            "{mode:o}: {err}"
        );
        assert!(!home.socket().exists());
    }

    // A symlink to a private directory is refused too: the check is on the path as given.
    fs::set_permissions(&run, fs::Permissions::from_mode(0o700)).unwrap();
    fs::rename(&run, home.dir.path().join("real")).unwrap();
    std::os::unix::fs::symlink(home.dir.path().join("real"), &run).unwrap();
    let err = home.run_failing();
    assert!(err.contains("not a symlink"), "{err}");

    fs::remove_file(&run).unwrap();
    let err = home.run_failing();
    assert!(err.contains("its directory does not exist"), "{err}");
}

/// Another account is denied by the OS (private directory, 0600 socket) and, once those are
/// opened up, by the peer check in code; a socket directory owned by another account is
/// refused. Needs passwordless `sudo` to run the CLI as `nobody` and `mkdir` as root; CI runs
/// it on Linux and macOS with `-- --ignored`.
#[test]
#[ignore = "needs passwordless sudo; run with -- --ignored"]
fn another_account_is_denied() {
    let home = Home::new();

    let foreign = home.dir.path().join("root-owned");
    let made = Command::new("sudo")
        .args(["-n", "mkdir", "-m", "700"])
        .arg(&foreign)
        .status()
        .unwrap();
    assert!(made.success());
    assert_eq!(fs::metadata(&foreign).unwrap().uid(), 0);
    home.write_config(format!(
        "socket = \"{}\"\n",
        foreign.join("hex.sock").display()
    ));
    let err = home.run_failing();
    assert!(err.contains("owned by the service's user"), "{err}");
    // The test's own directory, so it can remove the empty root-owned one.
    fs::remove_dir(&foreign).unwrap();
    home.write_config(format!("socket = \"{}\"\n", home.socket().display()));

    let server = home.start();

    // `nobody` cannot reach into the test's private temporary directory, so copy the CLI out.
    let bin = temp_dir("hex-cli");
    fs::set_permissions(bin.path(), fs::Permissions::from_mode(0o755)).unwrap();
    let cli = bin.path().join("hex-cli");
    fs::copy(cli_binary(), &cli).unwrap();
    let as_nobody = || {
        Command::new("sudo")
            .args(["-n", "-u", "nobody"])
            .arg(&cli)
            .arg("--socket")
            .arg(home.socket())
            .arg("status")
            .output()
            .unwrap()
    };

    let out = as_nobody();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(text(&out.stderr).contains("permission denied"), "{out:?}");

    // Open every OS layer up: only the in-code peer check is left.
    for dir in [home.dir.path(), &home.dir.path().join("run")] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::set_permissions(home.socket(), fs::Permissions::from_mode(0o666)).unwrap();
    let out = as_nobody();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(text(&out.stderr).contains("without answering"), "{out:?}");
    assert!(home.status().status.success());

    server.signal(libc::SIGTERM);
    let out = server.wait();
    assert!(
        text(&out.stderr).contains("is not the service's"),
        "{out:?}"
    );
}

#[test]
fn the_example_settings_are_valid() {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/hex.example.toml");
    let out = run_bounded(
        Command::new(SERVER)
            .arg("--config")
            .arg(example)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    // It gets past validation and stops at the placeholder's missing directory.
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains("its directory does not exist"),
        "{out:?}"
    );
}
