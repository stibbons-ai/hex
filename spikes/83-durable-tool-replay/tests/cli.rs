use std::process::Command;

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
