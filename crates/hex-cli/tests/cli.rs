//! The CLI against peers other than a running service. Also makes `cargo test` build the
//! `hex-cli` binary that the service walkthrough in hex-server drives.

use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const CLI: &str = env!("CARGO_BIN_EXE_hex-cli");

fn status(socket: &PathBuf) -> Output {
    Command::new(CLI)
        .arg("--socket")
        .arg(socket)
        .arg("status")
        .output()
        .unwrap()
}

/// A fresh directory for one test's socket; std only, as hex-cli has no dependencies.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hex-cli-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir(&dir).unwrap();
    dir
}

/// Serves one connection: reads the request line, answers `reply`, closes.
fn peer(socket: &PathBuf, reply: &'static [u8]) -> thread::JoinHandle<Vec<u8>> {
    let listener = UnixListener::bind(socket).unwrap();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut byte = [0u8; 1];
        while request.last() != Some(&b'\n') {
            stream.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        stream.write_all(reply).unwrap();
        request
    })
}

/// Runs the CLI's status query, killing it after 10 s so a hang fails the test instead of
/// stalling it. Returns its output and how long it took.
fn status_bounded(socket: &PathBuf) -> (Output, Duration) {
    let started = Instant::now();
    let mut child = Command::new(CLI)
        .arg("--socket")
        .arg(socket)
        .arg("status")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > Duration::from_secs(10) {
            child.kill().unwrap();
            panic!("hex-cli did not exit within 10 s");
        }
        thread::sleep(Duration::from_millis(10));
    }
    (child.wait_with_output().unwrap(), started.elapsed())
}

#[test]
fn a_silent_service_times_out() {
    let dir = scratch("silent");
    let socket = dir.join("hex.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    // Reads the request, never answers, holds the connection until the CLI goes away.
    let peer = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.read_to_end(&mut Vec::new());
    });
    let (out, took) = status_bounded(&socket);
    peer.join().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no answer within 3s"),
        "{out:?}"
    );
    assert!(took < Duration::from_secs(5), "{took:?}");
    fs::remove_dir_all(dir).unwrap();
}

unsafe extern "C" {
    fn listen(fd: i32, backlog: i32) -> i32;
}

#[test]
fn a_service_with_a_full_backlog_fails_within_the_deadline() {
    let dir = scratch("backlog");
    let socket = dir.join("hex.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    // SAFETY: re-listens on a valid listening socket with a backlog of 1 (macOS reads 0 as 128).
    assert_eq!(unsafe { listen(listener.as_raw_fd(), 1) }, 0);
    // Never accepted. Once the backlog is full, further connects block (Linux) or are refused
    // (macOS); blocked ones are released when the listener closes.
    for _ in 0..4 {
        let socket = socket.clone();
        thread::spawn(move || UnixStream::connect(socket));
    }
    thread::sleep(Duration::from_millis(200));

    let (out, took) = status_bounded(&socket);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        err.contains("no answer within 3s") || err.contains("hex is not running"),
        "{err}"
    );
    assert!(took < Duration::from_secs(5), "{took:?}");
    drop(listener);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn usage_errors_exit_2() {
    for args in [
        &[][..],
        &["status"],
        &["--socket", "/x", "stop"],
        &["--socket", "/x", "start", "alpha"],
        &["--sock", "/x", "status"],
        &["--socket", "/x", "retry"],
        &[
            "--socket",
            "/x",
            "retry",
            "op_01890a5d-ac96-574b-bcce-b302099a8057",
        ],
        &[
            "--socket",
            "/x",
            "inspect",
            "run_01890A5D-AC96-774B-BCCE-B302099A8057",
        ],
        &["--socket", "/x", "failed", "--after"],
        &[
            "--socket",
            "/x",
            "failed",
            "run_01890a5d-ac96-774b-bcce-b302099a8057",
        ],
    ] {
        let out = Command::new(CLI).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn without_a_service_it_says_not_running() {
    let dir = scratch("none");
    let out = status(&dir.join("hex.sock"));
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("hex is not running"),
        "{out:?}"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn shows_only_a_well_formed_status_never_peer_content() {
    let dir = scratch("peer");
    let socket = dir.join("hex.sock");

    let served = peer(&socket, b"status running uptime_secs=42\n");
    let out = status(&socket);
    assert_eq!(served.join().unwrap(), b"status\n");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "hex is running (uptime 42s)\n"
    );
    assert!(out.status.success());

    for (reply, cause) in [
        (&b"SENTINEL-77 from the peer\n"[..], "unexpected reply"),
        (
            &b"status running uptime_secs=SENTINEL-77\n"[..],
            "unexpected reply",
        ),
        (&b""[..], "without answering"),
    ] {
        fs::remove_file(&socket).unwrap();
        let served = peer(&socket, reply);
        let out = status(&socket);
        served.join().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(err.contains(cause) && !err.contains("SENTINEL"), "{err}");
        assert!(out.stdout.is_empty());
    }
    fs::remove_dir_all(dir).unwrap();
}

/// `unavailable` may follow a committed retry (the worker stopped after the commit), so only a
/// retry is told to repeat itself; a read is not.
#[test]
fn an_unavailable_retry_may_have_been_accepted() {
    let dir = scratch("unavailable");
    let socket = dir.join("hex.sock");
    let run = "run_01890a5d-ac96-774b-bcce-b302099a8057";
    let cause = "hex-cli: the service could not answer; its log names the cause\n";
    let hint = "hex-cli: the retry may have been accepted; repeat the same command to find out: \
                it never retries a run twice\n";
    for (command, reply, stderr) in [
        (
            "retry",
            &b"error unavailable\n"[..],
            format!("{cause}{hint}"),
        ),
        ("inspect", b"error unavailable\n", cause.to_owned()),
        // Received, then closed without a reply: it may have committed.
        (
            "retry",
            b"",
            format!(
                "hex-cli: the service closed the connection without answering (not \
                 authorized?)\n{hint}"
            ),
        ),
        (
            "retry",
            b"error run-succeeded\n",
            "hex-cli: the run succeeded; there is nothing to retry\n".to_owned(),
        ),
    ] {
        let _ = fs::remove_file(&socket);
        let served = peer(&socket, reply);
        let out = Command::new(CLI)
            .arg("--socket")
            .arg(&socket)
            .args([command, run])
            .output()
            .unwrap();
        assert_eq!(
            served.join().unwrap(),
            format!("{command} {run}\n").as_bytes()
        );
        assert_eq!(
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).as_ref(),
                String::from_utf8_lossy(&out.stderr).as_ref(),
            ),
            (Some(1), "", stderr.as_str()),
            "{command}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_overlong_socket_path_is_not_blamed_on_authorization() {
    // Longer than `sun_path` on every supported OS; rejected before contacting anything.
    let socket = std::env::temp_dir().join("a".repeat(120)).join("hex.sock");
    let out = status(&socket);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(err.contains("control socket:"), "{err}");
    assert!(!err.contains("not authorized"), "{err}");

    // Never sent, so a retry cannot have been accepted and repeating it resolves nothing.
    let out = Command::new(CLI)
        .arg("--socket")
        .arg(&socket)
        .args(["retry", "run_01890a5d-ac96-774b-bcce-b302099a8057"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(err.starts_with("hex-cli: control socket:"), "{err}");
    assert_eq!(err.lines().count(), 1, "{err}");
}
