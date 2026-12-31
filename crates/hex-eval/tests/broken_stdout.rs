use std::fs;
use std::process::Command;

use serde_json::Value;

// A parallel test could fork and hold the read end open on macOS.
#[test]
fn broken_stdout_fails_without_losing_published_reports() {
    let folder = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    fs::write(
        folder.path().join("one.eml"),
        concat!(
            "From: sender@example.test\r\nContent-Type: application/pdf\r\n",
            "Content-Disposition: attachment; filename=\"private-attachment.pdf\"\r\n\r\nbytes\r\n"
        ),
    )
    .unwrap();
    fs::write(
        folder.path().join("expected.json"),
        r#"{"intakes":[{"file":"one.eml","documents":[{"fileName":"private-label.pdf","documentDate":null}]}]}"#,
    )
    .unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);

    let output = Command::new(env!("CARGO_BIN_EXE_hex-eval"))
        .current_dir(cwd.path())
        .env_remove("CI")
        .arg(folder.path())
        .stdout(writer)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    let diagnostic = stderr.strip_suffix('\n').unwrap();
    assert!(!diagnostic.chars().any(char::is_control), "{stderr:?}");
    assert!(stderr.contains("Broken pipe"), "{stderr:?}");
    assert!(!stderr.contains("private-attachment.pdf"), "{stderr:?}");
    assert!(!stderr.contains("private-label.pdf"), "{stderr:?}");

    let mut runs = fs::read_dir(cwd.path().join("eval-results"))
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().unwrap().is_dir());
    let run = runs.next().unwrap().path();
    assert!(runs.next().is_none());
    let _: Value = serde_json::from_slice(&fs::read(run.join("report.json")).unwrap()).unwrap();
    assert!(run.join("report.md").is_file());
}
