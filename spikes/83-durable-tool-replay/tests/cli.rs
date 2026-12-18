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
