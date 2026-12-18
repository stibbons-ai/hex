use std::net::TcpListener;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const RUN: &str = "run_0190c6a2-5d1e-7c3a-9b0e-4f6a2d8c1e01";

/// Runs the binary; a worker that started serving instead of failing is killed after 10 s.
fn bounded(args: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_conversation-restate"))
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            panic!("still running after 10 s: {args:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

fn assert_refused(args: &[&str], error: &str) {
    let out = bounded(args);
    assert_eq!(out.status.code(), Some(2), "{args:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("conversation-restate: {error}\n"),
        "{args:?}"
    );
}

fn scratch_db(name: &str) -> String {
    let db = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_file(&db);
    db.to_str().unwrap().to_owned()
}

/// The last value of a repeated flag must not silently win; nothing runs.
#[test]
fn repeated_flags_are_rejected_before_any_effect() {
    let (first, second) = (scratch_db("cli-first.db"), scratch_db("cli-second.db"));
    assert_refused(
        &[
            "seed", "--db", &first, "--db", &second, "--run", RUN, "--work", "w",
        ],
        "repeated flag --db",
    );
    #[rustfmt::skip]
    assert_refused(
        &["worker", "--listen", "127.0.0.1:0", "--db", &first, "--model-url", "http://127.0.0.1:9",
          "--halt", "before-effect", "--halt", "after-effect"],
        "repeated flag --halt",
    );
    assert!(
        !std::path::Path::new(&first).exists() && !std::path::Path::new(&second).exists(),
        "nothing ran"
    );
}

/// Listener and model peer must be literal loopback socket addresses. None of these binds
/// or sends anything: each is refused before the runtime starts.
#[test]
fn non_loopback_listen_and_model_addresses_are_rejected() {
    let db = scratch_db("cli-loopback.db");
    let listen_error = "--listen must be a loopback IP:PORT";
    for listen in [
        "0.0.0.0:0",
        "[::]:0",
        "192.0.2.1:0",
        "localhost:0",
        "127.0.0.1",
        "not-an-address",
    ] {
        #[rustfmt::skip]
        assert_refused(
            &["worker", "--listen", listen, "--db", &db, "--model-url", "http://127.0.0.1:9"],
            listen_error,
        );
    }
    let url_error = "--model-url must be http://IP:PORT with a loopback IP";
    for url in [
        "http://192.0.2.1:9",
        "http://0.0.0.0:9",
        "http://[::]:9",
        "http://localhost:9",
        "http://127.0.0.1.example:9",
        "http://127.0.0.1:9@192.0.2.1:9",
        "http://user@127.0.0.1:9",
        "http://127.0.0.1:9/v1",
        "http://127.0.0.1:09",
        "https://127.0.0.1:9",
        "http://127.0.0.1",
        "127.0.0.1:9",
    ] {
        #[rustfmt::skip]
        assert_refused(
            &["worker", "--listen", "127.0.0.1:0", "--db", &db, "--model-url", url],
            url_error,
        );
    }
    assert!(!std::path::Path::new(&db).exists(), "nothing ran");
}

/// A real bind failure is the CLI error, not a panic while dropping the model's runtime.
#[test]
fn an_occupied_listen_port_is_a_cli_error() {
    let held = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = held.local_addr().unwrap().to_string();
    let db = scratch_db("cli-occupied.db");
    #[rustfmt::skip]
    let out = bounded(&["worker", "--listen", &addr, "--db", &db, "--model-url", "http://127.0.0.1:9"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.starts_with(&format!("conversation-restate: cannot listen on {addr}: ")),
        "{stderr}"
    );
    assert!(!std::path::Path::new(&db).exists(), "nothing ran");
}

#[test]
fn a_flag_without_value_is_rejected() {
    let db = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("cli-dangling.db");
    let _ = std::fs::remove_file(&db);
    let out = Command::new(env!("CARGO_BIN_EXE_conversation-restate"))
        .args(["seed", "--db", db.to_str().unwrap()])
        .args(["--run", "run_0190c6a2-5d1e-7c3a-9b0e-4f6a2d8c1e01"])
        .args(["--work", "w", "--halt"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "conversation-restate: --halt needs a value\n"
    );
    assert!(!db.exists(), "nothing ran");
}

/// A mistyped or other command's flag fails before the command does anything.
#[test]
fn unknown_and_wrong_command_flags_are_rejected() {
    let db = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("cli-unknown.db");
    let _ = std::fs::remove_file(&db);
    let db = db.to_str().unwrap();
    for (args, error) in [
        (
            // Unchecked, this worker would serve with no cut; the bad address makes it exit.
            vec![
                "worker",
                "--listen",
                "not-an-address",
                "--db",
                db,
                "--model-url",
                "http://127.0.0.1:9",
                "--hlat",
                "after-effect",
            ],
            "unknown flag --hlat for worker",
        ),
        (
            vec![
                "seed",
                "--db",
                db,
                "--run",
                "run_0190c6a2-5d1e-7c3a-9b0e-4f6a2d8c1e01",
                "--work",
                "w",
                "--halt",
                "before-effect",
            ],
            "unknown flag --halt for seed",
        ),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_conversation-restate"))
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            format!("conversation-restate: {error}\n")
        );
        assert!(!std::path::Path::new(db).exists(), "nothing ran: {args:?}");
    }
}
