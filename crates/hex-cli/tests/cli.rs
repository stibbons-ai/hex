//! The CLI against peers other than a running service. Also makes `cargo test` build the
//! `hex-cli` binary that the service walkthrough in hex-server drives.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::thread;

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

/// Serves one connection: reads the request, answers `reply`, closes.
fn peer(socket: &PathBuf, reply: &'static [u8]) -> thread::JoinHandle<Vec<u8>> {
    let listener = UnixListener::bind(socket).unwrap();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 7];
        stream.read_exact(&mut request).unwrap();
        stream.write_all(reply).unwrap();
        request.to_vec()
    })
}

#[test]
fn usage_errors_exit_2() {
    for args in [
        &[][..],
        &["status"],
        &["--socket", "/x", "stop"],
        &["--sock", "/x", "status"],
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
