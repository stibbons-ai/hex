use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

const MAIL: &str = "From: sender@example.test\r\nSubject: scripted Intake\r\n";
const PLAIN: &str = "From: sender@example.test\r\n\r\nNo attachments.\r\n";

fn eval(cwd: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hex-eval"));
    command.current_dir(cwd).env_remove("CI");
    command
}

fn git(cwd: &Path, args: &[&str], code: i32) -> String {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn labels(folder: &Path, value: Value) {
    fs::write(folder.join("expected.json"), value.to_string()).unwrap();
}

fn document(name: &str) -> Value {
    json!({"fileName": name, "documentDate": null})
}

fn multipart(parts: &[(&str, &str)]) -> String {
    let mut raw = format!("{MAIL}Content-Type: multipart/mixed; boundary=parts\r\n\r\n");
    for (kind, name) in parts {
        raw.push_str(&format!(
            "--parts\r\nContent-Type: {kind}\r\nContent-Disposition: attachment; filename=\"{name}\"\r\n\r\nbytes\r\n"
        ));
    }
    raw.push_str("--parts--\r\n");
    raw
}

fn reports(cwd: &Path, output: Output) -> (String, PathBuf, Value, String) {
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let run = stdout
        .lines()
        .last()
        .unwrap()
        .strip_prefix("Reports: ")
        .unwrap();
    assert!(run.starts_with("eval-results/"), "{stdout}");
    let path = cwd.join(run);
    let json = serde_json::from_slice(&fs::read(path.join("report.json")).unwrap()).unwrap();
    let markdown = fs::read_to_string(path.join("report.md")).unwrap();
    let run = PathBuf::from(run);
    (stdout, run, json, markdown)
}

#[test]
fn scores_private_intakes_with_the_real_detector_and_keeps_names_out_of_stdout_and_git() {
    let fixtures = tempfile::Builder::new()
        .prefix("secret-folder-")
        .tempdir()
        .unwrap();
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q"], 0);
    let f = fixtures.path();
    fs::write(
        f.join("secret-mixed.eml"),
        multipart(&[
            ("application/pdf", "kept.pdf"),
            ("image/png", "tiny.png"),
            (
                "application/pdf",
                "`[extra](https://example.test) www.example.test`.pdf",
            ),
        ]),
    )
    .unwrap();
    fs::write(
        f.join("secret-unnamed.eml"),
        format!("{MAIL}Content-Type: application/pdf\r\n\r\nbytes\r\n"),
    )
    .unwrap();
    fs::write(f.join("secret-broken.eml"), "not a header").unwrap();
    fs::write(f.join("secret-zero.eml"), PLAIN).unwrap();
    labels(
        f,
        json!({"intakes": [
            {"file": "secret-mixed.eml", "documents": [
                {"fileName": "kept.pdf", "documentDate": "2024-02-29"}, document("tiny.png")
            ]},
            {"file": "secret-unnamed.eml", "documents": [document("part-0")]},
            {"file": "secret-broken.eml", "documents": [document("missing\u{1b}\u{202e}.pdf")]},
            {"file": "secret-zero.eml", "documents": []}
        ]}),
    );
    let (stdout, run, report, markdown) =
        reports(repo.path(), eval(repo.path()).arg(f).output().unwrap());
    assert_eq!(
        stdout,
        format!(
            "Intakes: 4\nTP: 2, FP: 1, FN: 2\nPrecision: 0.666667, recall: 0.500000\nReports: {}\n",
            run.display()
        )
    );
    assert_eq!(
        report,
        json!({"set": "private", "warning": "Private fixtures. Do not commit or quote this report.", "summary": {
            "true_positives": 2, "false_positives": 1, "false_negatives": 2,
            "precision": 2.0 / 3.0, "recall": 0.5
        }, "intakes": [
            {"file": "secret-mixed.eml", "outcome": "extracted", "true_positives": 1, "misses": ["tiny.png"], "false_positives": ["`[extra](https://example.test) www.example.test`.pdf"]},
            {"file": "secret-unnamed.eml", "outcome": "extracted", "true_positives": 1, "misses": [], "false_positives": []},
            {"file": "secret-broken.eml", "outcome": "unreadable email", "true_positives": 0, "misses": ["missing\u{1b}\u{202e}.pdf"], "false_positives": []},
            {"file": "secret-zero.eml", "outcome": "no Documents", "true_positives": 0, "misses": [], "false_positives": []}
        ]})
    );
    assert!(markdown.contains("Do not commit or quote"));
    assert!(markdown.contains("Precision: 0.666667, recall: 0.500000"));
    assert!(markdown.contains("secret-mixed.eml"));
    assert!(markdown.contains("tiny.png"));
    assert!(markdown.contains(
        "- False positive: `` `[extra](https://example.test) www.example.test`.pdf ``\n"
    ));
    assert!(markdown.contains(r"missing\u{1b}\u{202e}.pdf"));
    assert!(!markdown.contains(['\u{1b}', '\u{202e}']));
    let raw_json = fs::read_to_string(repo.path().join(&run).join("report.json")).unwrap();
    assert!(!raw_json.contains(['\u{1b}', '\u{202e}']));
    assert_eq!(
        fs::metadata(repo.path().join(&run))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        git(
            repo.path(),
            &["status", "--short", "--untracked-files=all"],
            0
        ),
        ""
    );
    for file in ["report.json", "report.md"] {
        let path = run.join(file);
        git(
            repo.path(),
            &["check-ignore", "--no-index", "--", path.to_str().unwrap()],
            0,
        );
    }
    let (_, second, _, _) = reports(repo.path(), eval(repo.path()).arg(f).output().unwrap());
    assert_ne!(run, second);
}

#[test]
fn undefined_precision_and_recall_are_not_perfect_scores() {
    let f = tempfile::tempdir().unwrap();
    fs::write(f.path().join("plain.eml"), PLAIN).unwrap();
    labels(
        f.path(),
        json!({"intakes": [{"file": "plain.eml", "documents": []}]}),
    );
    let (stdout, _, report, markdown) = reports(
        f.path(),
        eval(f.path()).arg(f.path()).env("CI", "").output().unwrap(),
    );
    assert!(stdout.contains("Precision: n/a, recall: n/a"));
    assert!(markdown.contains("Precision: n/a, recall: n/a"));
    assert_eq!(
        report["summary"],
        json!({"true_positives": 0, "false_positives": 0, "false_negatives": 0, "precision": null, "recall": null})
    );
}

#[test]
fn refuses_in_ci_before_opening_a_fixture_folder() {
    let cwd = tempfile::tempdir().unwrap();
    let output = eval(cwd.path())
        .arg("missing-folder")
        .env("CI", "true")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "hex-eval: manual only; CI is set\n"
    );
    assert_eq!(fs::read_dir(cwd.path()).unwrap().count(), 0);
}

#[test]
fn extra_arguments_and_options_show_usage() {
    let cwd = tempfile::tempdir().unwrap();
    for args in [&["one", "two"][..], &["--unknown"][..]] {
        let output = eval(cwd.path()).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .contains("Usage: hex-eval [folder]")
        );
    }
    assert_eq!(fs::read_dir(cwd.path()).unwrap().count(), 0);
}

#[test]
fn rejects_invalid_labels_without_writing_reports() {
    let f = tempfile::tempdir().unwrap();
    fs::write(f.path().join("one.eml"), PLAIN).unwrap();
    let intake = |docs: Value| json!({"intakes": [{"file": "one.eml", "documents": docs}]});
    let empty = intake(json!([]));
    let mut unknown_set = empty.clone();
    unknown_set["extra"] = json!(true);
    let mut unknown_intake = empty.clone();
    unknown_intake["intakes"][0]["extra"] = json!(true);
    let mut null_description = empty.clone();
    null_description["intakes"][0]["description"] = Value::Null;
    for (value, diagnostic) in [
        (unknown_set, "unknown field"),
        (unknown_intake, "unknown field"),
        (null_description, "expected a string"),
        (
            intake(json!([{"fileName": "label", "documentDate": null, "extra": true}])),
            "unknown field",
        ),
        (
            intake(json!([{"fileName": "label"}])),
            "missing field `documentDate`",
        ),
        (
            intake(json!([{"fileName": "label", "documentDate": "2026-02-29"}])),
            "real calendar date",
        ),
        (
            intake(json!([{"fileName": "label", "documentDate": "2024-2-29"}])),
            "real calendar date",
        ),
        (
            intake(json!([{"fileName": "label", "documentDate": "1900-02-29"}])),
            "real calendar date",
        ),
        (
            intake(json!([{"fileName": "label", "documentDate": "2026-04-31"}])),
            "real calendar date",
        ),
        (intake(json!([document("")])), "empty fileName"),
        (
            intake(json!([document("dup"), document("dup")])),
            "duplicate fileName",
        ),
        (
            json!({"intakes": [empty["intakes"][0], empty["intakes"][0]]}),
            "duplicate file",
        ),
        (
            json!({"intakes": [{"file": "../one.eml", "documents": []}]}),
            "plain .eml file name",
        ),
        (
            json!({"intakes": [{"file": "sub\\one.eml", "documents": []}]}),
            "plain .eml file name",
        ),
        (
            json!({"intakes": [{"file": "one.txt", "documents": []}]}),
            "plain .eml file name",
        ),
        (
            json!({"intakes": [{"file": "missing.eml", "documents": []}]}),
            "missing.eml",
        ),
        (json!({"intakes": []}), "one.eml"),
    ] {
        labels(f.path(), value);
        let output = eval(f.path()).arg(f.path()).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("expected.json"), "{stderr}");
        assert!(
            stderr.contains(diagnostic),
            "expected {diagnostic} in {stderr}"
        );
        assert!(!f.path().join("eval-results").exists());
    }
}

#[test]
fn refuses_missing_malformed_or_nonregular_fixture_files() {
    let f = tempfile::tempdir().unwrap();
    let fail = |diagnostic: &str| {
        let output = eval(f.path()).arg(f.path()).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains("expected.json") && stderr.contains(diagnostic),
            "{stderr}"
        );
        assert!(!f.path().join("eval-results").exists());
    };
    fail("No such file");
    fs::write(f.path().join("expected.json"), "{").unwrap();
    fail("EOF");
    labels(
        f.path(),
        json!({"intakes": [{"file": "symlink.EML", "documents": []}]}),
    );
    fs::write(f.path().join("target"), PLAIN).unwrap();
    symlink("target", f.path().join("symlink.EML")).unwrap();
    fail("\"symlink.EML\": not a regular file");
}

#[test]
fn rejects_a_label_shared_by_multiple_candidates_even_if_only_one_is_eligible() {
    let f = tempfile::tempdir().unwrap();
    fs::write(
        f.path().join("ambiguous.eml"),
        multipart(&[("application/pdf", "same"), ("image/png", "same")]),
    )
    .unwrap();
    labels(
        f.path(),
        json!({"intakes": [{"file": "ambiguous.eml", "documents": [document("same")]}]}),
    );
    let output = eval(f.path()).arg(f.path()).output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("ambiguous.eml")
            && stderr.contains("ambiguous label")
            && stderr.contains("same"),
        "{stderr}"
    );
    assert!(!f.path().join("eval-results").exists());
}

#[test]
fn refuses_to_write_through_a_symlink_or_without_its_ignore_guard() {
    let cwd = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    labels(cwd.path(), json!({"intakes": []}));
    let results = cwd.path().join("eval-results");
    symlink(other.path(), &results).unwrap();
    let refused = || {
        let output = eval(cwd.path()).arg(cwd.path()).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .contains("eval-results")
        );
    };
    refused();
    assert_eq!(fs::read_dir(other.path()).unwrap().count(), 0);
    fs::remove_file(&results).unwrap();
    fs::create_dir(&results).unwrap();
    let ignore = results.join(".gitignore");
    fs::write(&ignore, "keep this\n").unwrap();
    refused();
    assert_eq!(fs::read_to_string(ignore).unwrap(), "keep this\n");
    assert_eq!(fs::read_dir(results).unwrap().count(), 1);
}
