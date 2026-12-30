use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

mod git_env;

const MAIL: &str = "From: sender@example.test\r\nSubject: scripted Intake\r\n";
const PLAIN: &str = "From: sender@example.test\r\n\r\nNo attachments.\r\n";
const CONTROL_FOLDER: &str = "fixtures\n\u{1b}";
const CONTROL_MAIL: &str = "one\n\u{1b}.eml";

fn eval(cwd: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hex-eval"));
    command.current_dir(cwd).env_remove("CI");
    command
}

fn shell_eval(cwd: &Path, script: &str) -> Command {
    let mut command = Command::new("sh");
    command
        .current_dir(cwd)
        .env_remove("CI")
        .args(["-c", script, env!("CARGO_BIN_EXE_hex-eval")]);
    command
}

fn git(cwd: &Path, args: &[&str], code: i32) -> String {
    let output = git_env::command(cwd).args(args).output().unwrap();
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn labels(folder: &Path, value: Value) {
    fs::write(folder.join("expected.json"), value.to_string()).unwrap();
}

fn document(name: &str) -> Value {
    json!({"fileName": name, "documentDate": null})
}

fn multipart(parts: &[(&str, Option<&str>)]) -> String {
    let mut raw = format!("{MAIL}Content-Type: multipart/mixed; boundary=parts\r\n\r\n");
    for (kind, name) in parts {
        raw.push_str(&format!("--parts\r\nContent-Type: {kind}\r\n"));
        if let Some(name) = name {
            raw.push_str(&format!(
                "Content-Disposition: attachment; filename=\"{name}\"\r\n"
            ));
        }
        raw.push_str("\r\nbytes\r\n");
    }
    raw.push_str("--parts--\r\n");
    raw
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn run_path(stdout: &str) -> &str {
    let run = stdout
        .lines()
        .last()
        .unwrap()
        .strip_prefix("Reports: ")
        .unwrap();
    let name = run.strip_prefix("eval-results/").unwrap();
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    assert!(
        name.split_once('-').map_or_else(
            || digits(name),
            |(millis, suffix)| digits(millis) && digits(suffix)
        ),
        "{stdout}"
    );
    run
}

fn reports(cwd: &Path, output: Output) -> (String, PathBuf, Value, String) {
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let run = run_path(&stdout);
    let path = cwd.join(run);
    let json = serde_json::from_slice(&fs::read(path.join("report.json")).unwrap()).unwrap();
    let markdown = fs::read_to_string(path.join("report.md")).unwrap();
    let run = PathBuf::from(run);
    (stdout, run, json, markdown)
}

#[test]
fn cli_git_commands_ignore_repository_environment() {
    git_env::assert_git_isolated(
        "scores_private_intakes_with_the_real_detector_and_keeps_names_out_of_stdout_and_git",
    );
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
    let backtick_names = [1, 79, 80].map(|count| format!("{} **example**.pdf", "`".repeat(count)));
    let linked_name = "`[extra](https://example.test) www.example.test`.pdf";
    let mixed = "secret-`**mixed**`.eml";
    let missing = "missing\u{1b}\u{202e}\u{7f}\u{e0001}.pdf";
    fs::write(
        f.join(mixed),
        multipart(&[
            ("application/pdf", Some("kept.pdf")),
            ("image/png", Some("tiny.png")),
            ("application/pdf", Some(linked_name)),
            ("application/pdf", Some(&backtick_names[0])),
            ("application/pdf", Some(&backtick_names[1])),
            ("application/pdf", Some(&backtick_names[2])),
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
            {"file": mixed, "documents": [
                {"fileName": "kept.pdf", "documentDate": "2024-02-29"}, document("tiny.png")
            ]},
            {"file": "secret-unnamed.eml", "documents": [document("part-0")]},
            {"file": "secret-broken.eml", "documents": [document(missing)]},
            {"file": "secret-zero.eml", "documents": []}
        ]}),
    );
    let (stdout, run, report, markdown) =
        reports(repo.path(), eval(repo.path()).arg(f).output().unwrap());
    assert_eq!(
        stdout,
        format!(
            "Intakes: 4\nTP: 2, FP: 4, FN: 2\nPrecision: 0.333333, recall: 0.500000\nReports: {}\n",
            run.display()
        )
    );
    assert_eq!(
        report,
        json!({"set": "private", "warning": "Private fixtures. Do not commit or quote this report.", "summary": {
            "true_positives": 2, "false_positives": 4, "false_negatives": 2,
            "precision": 1.0 / 3.0, "recall": 0.5
        }, "intakes": [
            {"file": mixed, "outcome": "extracted", "true_positives": 1, "misses": ["tiny.png"], "false_positives": [linked_name, backtick_names[0], backtick_names[1], backtick_names[2]]},
            {"file": "secret-unnamed.eml", "outcome": "extracted", "true_positives": 1, "misses": [], "false_positives": []},
            {"file": "secret-broken.eml", "outcome": "unreadable email", "true_positives": 0, "misses": [missing], "false_positives": []},
            {"file": "secret-zero.eml", "outcome": "no Documents", "true_positives": 0, "misses": [], "false_positives": []}
        ]})
    );
    let (header, intakes) = markdown.split_once("\n## ").unwrap();
    assert!(header.contains("Do not commit or quote"));
    assert!(header.contains("Precision: 0.333333, recall: 0.500000"));
    let [one, many, longest] = [1, 79, 80].map(|count| r"\u{60}".repeat(count));
    assert_eq!(
        intakes,
        format!(
            r#"` secret-\u{{60}}**mixed**\u{{60}}.eml `

- Outcome: extracted
- True positives: 1
- Miss: ` tiny.png `
- False positive: ` \u{{60}}[extra](https://example.test) www.example.test\u{{60}}.pdf `
- False positive: ` {one} **example**.pdf `
- False positive: ` {many} **example**.pdf `
- False positive: ` {longest} **example**.pdf `

## ` secret-unnamed.eml `

- Outcome: extracted
- True positives: 1

## ` secret-broken.eml `

- Outcome: unreadable email
- True positives: 0
- Miss: ` missing\u{{1b}}\u{{202e}}\u{{7f}}\u{{e0001}}.pdf `

## ` secret-zero.eml `

- Outcome: no Documents
- True positives: 0
"#
        )
    );
    assert!(!markdown.contains(['\u{1b}', '\u{202e}', '\u{7f}', '\u{e0001}']));
    let run_dir = repo.path().join(&run);
    let raw_json = fs::read_to_string(run_dir.join("report.json")).unwrap();
    assert!(
        raw_json.contains(r"missing\u001b\u202e\u007f\udb40\udc01.pdf"),
        "{raw_json:?}"
    );
    assert!(!raw_json.contains(['\u{1b}', '\u{202e}', '\u{7f}', '\u{e0001}']));
    assert_eq!(mode(&run_dir), 0o700);
    let mut entries: Vec<_> = fs::read_dir(run_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    entries.sort_unstable();
    assert_eq!(entries, ["report.json", "report.md"]);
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
        assert_eq!(mode(&repo.path().join(&path)), 0o600);
        git(
            repo.path(),
            &["check-ignore", "--no-index", "--", path.to_str().unwrap()],
            0,
        );
    }
}

#[test]
fn report_guards_work_under_a_restrictive_umask() {
    let fixtures = tempfile::tempdir().unwrap();
    labels(fixtures.path(), json!({"intakes": []}));
    for existing_root in [true, false] {
        let repo = tempfile::tempdir().unwrap();
        let cwd = repo.path();
        git(cwd, &["init", "-q"], 0);
        let root = cwd.join("eval-results");
        if existing_root {
            fs::create_dir(&root).unwrap();
            fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let output = shell_eval(cwd, r#"umask 0422; exec "$0" "$@""#)
            .arg(fixtures.path())
            .output()
            .unwrap();
        assert!(
            output.status.success() && output.stderr.is_empty(),
            "{output:?}"
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let run = Path::new(run_path(&stdout));
        assert_eq!(mode(&root.join(".gitignore")), 0o644);
        assert_eq!(mode(&cwd.join(run)), 0o700);
        assert_eq!(mode(&root), if existing_root { 0o755 } else { 0o700 });
        for file in ["report.json", "report.md"] {
            let path = run.join(file);
            assert_eq!(mode(&cwd.join(&path)), 0o600);
            assert!(!fs::read(cwd.join(&path)).unwrap().is_empty());
            git(
                cwd,
                &["check-ignore", "--no-index", "--", path.to_str().unwrap()],
                0,
            );
        }
        assert_eq!(
            git(cwd, &["status", "--short", "--untracked-files=all"], 0),
            ""
        );
    }
}

#[test]
fn reports_in_guarded_results_without_directory_read_permission() {
    let fixtures = tempfile::tempdir().unwrap();
    labels(fixtures.path(), json!({"intakes": []}));
    let repo = tempfile::tempdir().unwrap();
    let cwd = repo.path();
    let root = cwd.join("eval-results");
    fs::create_dir(&root).unwrap();
    let ignore = root.join(".gitignore");
    fs::write(&ignore, b"*\n").unwrap();
    fs::set_permissions(&ignore, fs::Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o300)).unwrap();

    let output = eval(cwd).arg(fixtures.path()).output();
    let metadata = fs::metadata(&root);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(metadata.unwrap().permissions().mode() & 0o777, 0o300);
    reports(cwd, output.unwrap());
}

#[test]
fn refuses_nonempty_unguarded_results_without_hiding_existing_files() {
    let fixtures = tempfile::tempdir().unwrap();
    labels(fixtures.path(), json!({"intakes": []}));
    let repo = tempfile::tempdir().unwrap();
    let cwd = repo.path();
    git(cwd, &["init", "-q"], 0);
    let root = cwd.join("eval-results");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    let unrelated = root.join("unrelated.txt");
    fs::write(&unrelated, b"existing bytes\n").unwrap();

    let stderr = failure_stderr(eval(cwd).arg(fixtures.path()).output().unwrap());
    assert!(stderr.starts_with("hex-eval: eval-results: "), "{stderr:?}");
    assert!(
        stderr.contains("move the files or run elsewhere"),
        "{stderr:?}"
    );
    assert!(!stderr.contains("unrelated.txt"), "{stderr:?}");
    assert!(!root.join(".gitignore").exists());
    assert_eq!(fs::read(&unrelated).unwrap(), b"existing bytes\n");
    assert_eq!(mode(&root), 0o755);

    fs::set_permissions(&root, fs::Permissions::from_mode(0o300)).unwrap();
    let output = eval(cwd).arg(fixtures.path()).output();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();

    failure_stderr(output.unwrap());
    assert!(!root.join(".gitignore").exists());
    assert_eq!(fs::read(unrelated).unwrap(), b"existing bytes\n");
    let entries: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, ["unrelated.txt"]);
    assert_eq!(
        git(cwd, &["status", "--short", "--untracked-files=all"], 0),
        "?? eval-results/unrelated.txt\n"
    );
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
fn scores_absent_labels_and_missing_or_empty_part_names() {
    let tiny = multipart(&[("image/png", Some("tiny.png"))]);
    let nameless = multipart(&[("text/plain", None), ("application/pdf", None)]);
    let empty_name = multipart(&[("text/plain", None), ("application/pdf", Some(""))]);
    // Parts indexed inside an unencoded attached email are excluded from scoring and positions.
    let attached_email = format!(
        "{MAIL}Content-Type: multipart/mixed; boundary=outer\r\n\r\n\
         --outer\r\nContent-Type: message/rfc822\r\n\r\n\
         Content-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"nested.pdf\"\r\n\r\n\
         %PDF-nested\r\n\
         --outer\r\nContent-Type: application/pdf\r\n\r\n%PDF-sibling\r\n--outer--\r\n"
    );
    // A base64-encoded attached email is not opened.
    let encoded_email = format!(
        "{MAIL}Content-Type: multipart/mixed; boundary=outer\r\n\r\n\
         --outer\r\nContent-Type: message/rfc822\r\nContent-Transfer-Encoding: base64\r\n\r\n\
         Q29udGVudC1UeXBlOiBtdWx0aXBhcnQvbWl4ZWQ7IGJvdW5kYXJ5PWlubmVyDQoNCi0taW5uZXINCkNv\r\n\
         bnRlbnQtVHlwZTogYXBwbGljYXRpb24vcGRmDQpDb250ZW50LURpc3Bvc2l0aW9uOiBhdHRhY2htZW50\r\n\
         OyBmaWxlbmFtZT0ibmVzdGVkLnBkZiINCg0KJVBERi1uZXN0ZWQNCi0taW5uZXItLQ0K\r\n\
         --outer\r\nContent-Type: application/pdf\r\n\r\n%PDF-sibling\r\n--outer--\r\n"
    );
    let image = format!("{}\r\n", "A".repeat(76)).repeat(360); // 20,520 decoded bytes.
    let scan = format!(
        "{MAIL}Content-Type: multipart/related; boundary=parts\r\n\r\n\
         --parts\r\nContent-Type: text/html\r\n\r\n<img src=\"cid:decoration\">\r\n\
         --parts\r\nContent-Type: image/png\r\nContent-ID: <decoration>\r\n\
         Content-Disposition: attachment; filename=\"decoration.png\"\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n{image}\
         --parts\r\nContent-Type: image/png\r\n\
         Content-Disposition: attachment; filename=\"scan.png\"\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n{image}--parts--\r\n"
    );
    let matched = |raw, name| {
        (
            raw,
            json!([document(name)]),
            "TP: 1, FP: 0, FN: 0",
            "Precision: 1.000000, recall: 1.000000",
            json!({"true_positives": 1, "false_positives": 0, "false_negatives": 0, "precision": 1.0, "recall": 1.0}),
            json!({"file": "one.eml", "outcome": "extracted", "true_positives": 1, "misses": [], "false_positives": []}),
        )
    };
    for (raw, documents, counts, ratios, summary, row) in [
        (
            tiny.as_str(),
            json!([document("absent.pdf")]),
            "TP: 0, FP: 0, FN: 1",
            "Precision: n/a, recall: 0.000000",
            json!({"true_positives": 0, "false_positives": 0, "false_negatives": 1, "precision": null, "recall": 0.0}),
            json!({"file": "one.eml", "outcome": "no Documents", "true_positives": 0, "misses": ["absent.pdf"], "false_positives": []}),
        ),
        (
            nameless.as_str(),
            json!([]),
            "TP: 0, FP: 1, FN: 0",
            "Precision: 0.000000, recall: n/a",
            json!({"true_positives": 0, "false_positives": 1, "false_negatives": 0, "precision": 0.0, "recall": null}),
            json!({"file": "one.eml", "outcome": "extracted", "true_positives": 0, "misses": [], "false_positives": ["part-2"]}),
        ),
        matched(nameless.as_str(), "part-2"),
        matched(empty_name.as_str(), "part-2"),
        matched(attached_email.as_str(), "part-2"),
        matched(encoded_email.as_str(), "part-2"),
        matched(scan.as_str(), "scan.png"),
    ] {
        let f = tempfile::tempdir().unwrap();
        fs::write(f.path().join("one.eml"), raw).unwrap();
        labels(
            f.path(),
            json!({"intakes": [{"file": "one.eml", "documents": documents}]}),
        );
        let (stdout, run, report, _) =
            reports(f.path(), eval(f.path()).arg(f.path()).output().unwrap());
        assert_eq!(
            stdout,
            format!(
                "Intakes: 1\n{counts}\n{ratios}\nReports: {}\n",
                run.display()
            )
        );
        assert_eq!(report["summary"], summary);
        assert_eq!(report["intakes"], json!([row]));
    }
}

#[test]
fn refuses_in_ci_before_opening_a_fixture_folder() {
    let cwd = tempfile::tempdir().unwrap();
    for ci in ["true", "0"] {
        let output = eval(cwd.path())
            .arg("missing-folder")
            .env("CI", ci)
            .output()
            .unwrap();
        assert_eq!(failure_stderr(output), "hex-eval: manual only; CI is set\n");
        assert_eq!(fs::read_dir(cwd.path()).unwrap().count(), 0);
    }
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

fn fixture_refusal(fixtures: &Path, cwd: &Path) -> String {
    let stderr = failure_stderr(eval(cwd).arg(fixtures).output().unwrap());
    assert_eq!(fs::read_dir(cwd).unwrap().count(), 0);
    stderr
}

fn failure_stderr(output: Output) -> String {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    let diagnostic = stderr.strip_suffix('\n').unwrap();
    assert!(!diagnostic.chars().any(char::is_control), "{stderr:?}");
    stderr
}

fn private_io_fixture(folder: &Path, file: &str) -> PathBuf {
    let eml = folder.join(file);
    fs::write(
        &eml,
        multipart(&[("application/pdf", Some("private-attachment.pdf"))]),
    )
    .unwrap();
    labels(
        folder,
        json!({"intakes": [{"file": file, "documents": [document("private-label.pdf")]}]}),
    );
    eml
}

#[test]
fn label_failure_escapes_control_characters_in_fixture_paths() {
    let parent = tempfile::tempdir().unwrap();
    let folder = parent.path().join(CONTROL_FOLDER);
    let cwd = tempfile::tempdir().unwrap();
    fs::create_dir_all(folder.join(CONTROL_MAIL)).unwrap();
    labels(
        &folder,
        json!({"intakes": [{"file": CONTROL_MAIL, "documents": []}]}),
    );

    let stderr = fixture_refusal(&folder, cwd.path());
    assert!(
        stderr.contains(r"fixtures\n\u{1b}/expected.json"),
        "{stderr:?}"
    );
    assert!(
        stderr.contains(r#""one\n\u{1b}.eml": not a regular file"#),
        "{stderr:?}"
    );
}

#[test]
fn late_read_failure_names_only_the_fixture_and_writes_no_reports() {
    let parent = tempfile::tempdir().unwrap();
    let folder = parent.path().join(CONTROL_FOLDER);
    let cwd = tempfile::tempdir().unwrap();
    fs::create_dir(&folder).unwrap();
    let eml = private_io_fixture(&folder, CONTROL_MAIL);
    fs::set_permissions(&eml, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&eml).is_ok() {
        eprintln!("Skipping late read failure: runner can open a mode-0000 file");
        return;
    }

    let output = eval(cwd.path()).arg(&folder).output();
    fs::set_permissions(&eml, fs::Permissions::from_mode(0o600)).unwrap();
    let stderr = failure_stderr(output.unwrap());
    assert!(
        stderr.contains(r"fixtures\n\u{1b}/one\n\u{1b}.eml"),
        "{stderr:?}"
    );
    assert!(!cwd.path().join("eval-results").exists());
    assert!(stderr.contains("Permission denied"), "{stderr:?}");
    assert!(!stderr.contains("private-attachment.pdf"), "{stderr:?}");
    assert!(!stderr.contains("private-label.pdf"), "{stderr:?}");
}

#[test]
fn refuses_unreadable_labels_or_unlistable_fixture_folder() {
    let folder = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    private_io_fixture(folder.path(), "one.eml");
    fs::write(folder.path().join("unlabelled.eml"), PLAIN).unwrap();

    let expected = folder.path().join("expected.json");
    for (path, restricted) in [(expected.as_path(), 0o000), (folder.path(), 0o300)] {
        let original = fs::metadata(path).unwrap().permissions();
        fs::set_permissions(path, fs::Permissions::from_mode(restricted)).unwrap();
        let can_bypass = if restricted == 0 {
            fs::File::open(path).is_ok()
        } else {
            fs::read_dir(path).is_ok()
        };
        let output = (!can_bypass).then(|| eval(cwd.path()).arg(folder.path()).output());
        fs::set_permissions(path, original).unwrap();

        let Some(output) = output else {
            eprintln!("Skipping permission refusal: runner can access mode {restricted:04o}");
            continue;
        };
        let stderr = failure_stderr(output.unwrap());
        assert!(
            stderr.contains("expected.json") && stderr.contains("Permission denied"),
            "{stderr:?}"
        );
        assert!(!stderr.contains("private-attachment.pdf"), "{stderr:?}");
        assert!(!stderr.contains("private-label.pdf"), "{stderr:?}");
        assert!(!cwd.path().join("eval-results").exists());
    }
}

#[test]
fn failed_ignore_guard_initialization_leaves_git_clean_and_allows_retry() {
    let folder = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let cwd = repo.path();
    git(cwd, &["init", "-q"], 0);
    private_io_fixture(folder.path(), "one.eml");

    let output = shell_eval(cwd, r#"trap '' XFSZ && ulimit -f 0 && exec "$0" "$@""#)
        .arg(folder.path())
        .output()
        .unwrap();
    let stderr = failure_stderr(output);
    assert!(stderr.starts_with("hex-eval: eval-results: "), "{stderr:?}");
    assert!(stderr.contains("File too large"), "{stderr:?}");
    assert!(!cwd.join("eval-results/.gitignore").exists());
    let status = ["status", "--short", "--untracked-files=all"];
    assert_eq!(git(cwd, &status, 0), "");

    reports(cwd, eval(cwd).arg(folder.path()).output().unwrap());
    assert_eq!(git(cwd, &status, 0), "");
}

#[cfg(target_os = "macos")]
#[test]
fn failed_guard_chmod_cannot_publish_an_ignore_guard() {
    let folder = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let cwd = repo.path();
    git(cwd, &["init", "-q"], 0);
    private_io_fixture(folder.path(), "one.eml");
    let root = cwd.join("eval-results");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();

    let output = Command::new("/usr/bin/sandbox-exec")
        .current_dir(cwd)
        .env_remove("CI")
        .args([
            "-p",
            r#"(version 1)(allow default)(deny file-write-mode file-write-unlink (regex #"/eval-results/[.]gitignore$"))"#,
            env!("CARGO_BIN_EXE_hex-eval"),
        ])
        .arg(folder.path())
        .output()
        .unwrap();
    let stderr = failure_stderr(output);
    assert!(stderr.contains("Operation not permitted"), "{stderr:?}");
    assert!(
        stderr.contains("could not remove failed .gitignore"),
        "{stderr:?}"
    );
    assert_eq!(fs::read(root.join(".gitignore")).unwrap(), b"");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

    let stderr = failure_stderr(eval(cwd).arg(folder.path()).output().unwrap());
    assert!(stderr.contains("existing .gitignore must"), "{stderr:?}");
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);
}

#[test]
fn late_report_write_failure_does_not_print_a_success_summary() {
    let folder = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    private_io_fixture(folder.path(), "one.eml");
    let root = cwd.path().join("eval-results");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let ignore = root.join(".gitignore");
    fs::write(&ignore, "*\n").unwrap();
    fs::set_permissions(&ignore, fs::Permissions::from_mode(0o644)).unwrap();

    let output = shell_eval(
        cwd.path(),
        r#"trap '' XFSZ && ulimit -f 0 && exec "$0" "$@""#,
    )
    .arg(folder.path())
    .output()
    .unwrap();
    let stderr = failure_stderr(output);
    assert!(stderr.starts_with("hex-eval: eval-results: "), "{stderr:?}");
    assert!(stderr.contains("File too large"), "{stderr:?}");
    assert!(!stderr.contains("private-attachment.pdf"), "{stderr:?}");
    assert!(!stderr.contains("private-label.pdf"), "{stderr:?}");
}

fn oversized_markdown_fixture(folder: &Path) {
    private_io_fixture(folder, "one.eml");
    let label = format!("private-label-{} **example**.pdf", "`".repeat(1000));
    labels(
        folder,
        json!({"intakes": [{"file": "one.eml", "documents": [document(&label)]}]}),
    );
}

fn only_run(cwd: &Path) -> PathBuf {
    let mut runs = fs::read_dir(cwd.join("eval-results"))
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().unwrap().is_dir());
    let run = runs.next().unwrap().path();
    assert!(runs.next().is_none());
    run
}

#[test]
fn markdown_write_failure_keeps_complete_json_and_prints_no_success_summary() {
    let folder = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    oversized_markdown_fixture(folder.path());

    let output = shell_eval(
        cwd.path(),
        r#"trap '' XFSZ && ulimit -f 4 && exec "$0" "$@""#,
    )
    .arg(folder.path())
    .output()
    .unwrap();
    let stderr = failure_stderr(output);
    assert!(stderr.starts_with("hex-eval: eval-results: "), "{stderr:?}");
    assert!(stderr.contains("File too large"), "{stderr:?}");
    assert!(!stderr.contains("private-attachment.pdf"), "{stderr:?}");
    assert!(!stderr.contains("private-label-"), "{stderr:?}");

    let run = only_run(cwd.path());
    let raw = fs::read(run.join("report.json")).unwrap();
    let report: Value = serde_json::from_slice(&raw).unwrap();
    let entries: Vec<_> = fs::read_dir(run)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, ["report.json"]);
    let (_, _, complete, markdown) = reports(
        cwd.path(),
        eval(cwd.path()).arg(folder.path()).output().unwrap(),
    );
    assert_eq!(report, complete);
    // Shells use either 512- or 1024-byte blocks for ulimit -f.
    assert!(raw.len() < 4 * 512);
    assert!(markdown.len() > 4 * 1024);
}

#[test]
fn interrupted_markdown_write_does_not_publish_partial_report() {
    const SIGXFSZ: i32 = 25; // macOS and Linux
    let folder = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let cwd = repo.path();
    git(cwd, &["init", "-q"], 0);
    oversized_markdown_fixture(folder.path());

    let output = shell_eval(cwd, r#"ulimit -c 0 && ulimit -f 4 && exec "$0" "$@""#)
        .arg(folder.path())
        .output()
        .unwrap();
    assert_eq!(output.status.signal(), Some(SIGXFSZ), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");

    let run = only_run(cwd);
    let report: Value =
        serde_json::from_slice(&fs::read(run.join("report.json")).unwrap()).unwrap();
    for entry in fs::read_dir(run).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() != "report.json" {
            assert_eq!(entry.file_name(), "report.md.tmp");
            assert_eq!(mode(&entry.path()), 0o600);
        }
    }
    assert_eq!(
        git(cwd, &["status", "--short", "--untracked-files=all"], 0),
        ""
    );

    let (_, _, complete, _) = reports(cwd, eval(cwd).arg(folder.path()).output().unwrap());
    assert_eq!(report, complete);
}

#[test]
fn rejects_invalid_labels_without_writing_reports() {
    let f = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    fs::write(f.path().join("one.eml"), PLAIN).unwrap();
    let mut control = json!({"intakes": [{
        "file": "one.eml",
        "description": "valid",
        "documents": [
            {"fileName": "private-attachment.pdf", "documentDate": "2024-02-29"},
            {"fileName": "other.pdf", "documentDate": "2000-02-29"},
            {"fileName": "april.pdf", "documentDate": "2026-04-30"},
            {"fileName": "january.pdf", "documentDate": "2026-01-31"}
        ]
    }]});
    labels(f.path(), control.clone());
    let valid_cwd = tempfile::tempdir().unwrap();
    reports(
        valid_cwd.path(),
        eval(valid_cwd.path()).arg(f.path()).output().unwrap(),
    );

    let marker = "PRIVATE_MARKER_NOT_AN_ACTUAL_FIXTURE.eml";
    control["intakes"][0]["file"] = json!(marker);
    let invalid = "invalid labels";
    let invalid_file = "Intake 1: file is not a plain .eml file name";
    let missing_file = "Intake 1: no .eml with that exact file name";
    let intake = "/intakes/0";
    let doc = "/intakes/0/documents/0";
    let second_doc = "/intakes/0/documents/1";
    let invalid_date =
        "Intake 1: Document 1: documentDate is not a real calendar date YYYY-MM-DD or null";
    for (parent, key, value, diagnostic) in [
        ("", "private\u{1b}[31mname", Some(json!(true)), invalid),
        (intake, "extra-intake", Some(json!(true)), invalid),
        (intake, "description", Some(Value::Null), invalid),
        (doc, "extra-document", Some(json!(true)), invalid),
        (doc, "documentDate", None, invalid),
        (doc, "documentDate", Some(json!(20240229)), invalid),
        (
            second_doc,
            "documentDate",
            Some(json!("2100-02-29")),
            "Intake 1: Document 2: documentDate is not a real calendar date YYYY-MM-DD or null",
        ),
        (doc, "fileName", None, invalid),
        (doc, "fileName", Some(json!(42)), invalid),
        (intake, "file", None, invalid),
        (intake, "documents", None, invalid),
        (intake, "documents", Some(json!(true)), invalid),
        ("", "intakes", None, invalid),
        (
            doc,
            "fileName",
            Some(json!("")),
            "Intake 1: Document 1: empty fileName",
        ),
        (
            second_doc,
            "fileName",
            Some(json!("private-attachment.pdf")),
            "Intake 1: Document 2: duplicate fileName",
        ),
        (
            "",
            "intakes",
            Some(json!([control["intakes"][0], control["intakes"][0]])),
            "Intake 2: duplicate file",
        ),
        (
            intake,
            "file",
            Some(json!("private/customer-name.pdf")),
            invalid_file,
        ),
        (intake, "file", Some(json!("../one.eml")), invalid_file),
        (intake, "file", Some(json!("sub\\one.eml")), invalid_file),
        (intake, "file", Some(json!("one.txt")), invalid_file),
        (intake, "file", Some(json!(".eml")), invalid_file),
        (intake, "file", Some(json!("one\0.eml")), invalid_file),
        (
            "",
            "intakes",
            Some(json!([
                control["intakes"][0],
                {"file": "private/customer-name.pdf", "documents": []}
            ])),
            "Intake 2: file is not a plain .eml file name",
        ),
        (intake, "file", Some(json!(marker)), missing_file),
        (intake, "file", Some(json!("ONE.eml")), missing_file),
        ("", "intakes", Some(json!([])), "one.eml"),
    ]
    .into_iter()
    .chain(
        [
            "2026-02-29",
            "2024-2-29",
            "1900-02-29",
            "2026-04-31",
            "2024/02/29",
            "2024-02/29",
            "2024-01-32",
            "2024-02-2x",
            "0000-02-29",
            "2024-00-29",
            "2024-02-00",
            "2024-13-29",
        ]
        .map(|date| (doc, "documentDate", Some(json!(date)), invalid_date)),
    ) {
        let mut labels_json = control.clone();
        let object = labels_json
            .pointer_mut(parent)
            .unwrap()
            .as_object_mut()
            .unwrap();
        if let Some(value) = value {
            object.insert(key.into(), value);
        } else {
            assert!(object.remove(key).is_some());
        }
        fs::write(f.path().join("expected.json"), labels_json.to_string()).unwrap();
        let stderr = fixture_refusal(f.path(), cwd.path());
        if key == "documentDate"
            && let Some(date) = labels_json.pointer(parent).unwrap()[key].as_str()
        {
            assert!(!stderr.contains(date), "{stderr:?}");
        }
        for secret in [
            marker,
            "ONE.eml",
            "private-attachment.pdf",
            "extra-intake",
            "extra-document",
            "[31mname",
            "customer-name.pdf",
            "../one.eml",
            r"sub\\one.eml",
            r"sub\one.eml",
            "one.txt",
            r"one\0.eml",
        ] {
            assert!(!stderr.contains(secret), "{stderr:?}");
        }
        if diagnostic.starts_with("Intake ") {
            let path = f.path().join("expected.json");
            assert_eq!(stderr, format!("hex-eval: {path:?}: {diagnostic}\n"));
        } else {
            assert!(
                stderr.contains("expected.json") && stderr.contains(diagnostic),
                "{parent}/{key}: {stderr}"
            );
        }
        if diagnostic == invalid {
            assert!(stderr.contains("line 1 column "), "{stderr}");
        }
    }
}

fn assert_label_data_refused(raw: &str) {
    let folder = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    fs::write(folder.path().join("one.eml"), PLAIN).unwrap();
    let path = folder.path().join("expected.json");
    fs::write(&path, raw).unwrap();

    let stderr = fixture_refusal(folder.path(), cwd.path());
    let prefix = format!("hex-eval: {path:?}: invalid labels data at line 1 column ");
    let column = stderr
        .strip_prefix(&prefix)
        .and_then(|value| value.strip_suffix('\n'))
        .and_then(|value| value.parse::<usize>().ok());
    assert!(column.is_some(), "{stderr:?}");
}

#[test]
fn rejects_positional_label_set() {
    assert_label_data_refused(
        r#"[[{"file":"one.eml","documents":[{"fileName":"private-label.pdf","documentDate":null}]}]]"#,
    );
}

#[test]
fn rejects_positional_intake_label() {
    assert_label_data_refused(
        r#"{"intakes":[["one.eml","private-description",[{"fileName":"private-label.pdf","documentDate":null}]]]}"#,
    );
}

#[test]
fn rejects_positional_document_label() {
    assert_label_data_refused(
        r#"{"intakes":[{"file":"one.eml","documents":[["private-label.pdf",null]]}]}"#,
    );
}

#[test]
fn rejects_duplicate_label_key() {
    assert_label_data_refused(
        r#"{"intakes":[{"file":"one.eml","documents":[{"fileName":"private-label.pdf","fileName":"duplicate-label.pdf","documentDate":null}]}]}"#,
    );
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
    fail("invalid labels JSON at line 1 column ");
    labels(
        f.path(),
        json!({"intakes": [{"file": "symlink.EML", "documents": []}]}),
    );
    fs::write(f.path().join("target"), PLAIN).unwrap();
    symlink("target", f.path().join("symlink.EML")).unwrap();
    fail("\"symlink.EML\": not a regular file");
}

#[test]
fn refuses_symlinked_expected_json() {
    let f = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let valid_cwd = tempfile::tempdir().unwrap();
    labels(f.path(), json!({"intakes": []}));
    reports(
        valid_cwd.path(),
        eval(valid_cwd.path()).arg(f.path()).output().unwrap(),
    );
    let expected = f.path().join("expected.json");
    fs::rename(&expected, f.path().join("target")).unwrap();
    symlink("target", expected).unwrap();
    let stderr = fixture_refusal(f.path(), cwd.path());
    assert!(
        stderr.contains("expected.json") && stderr.contains("not a regular file"),
        "{stderr}"
    );
}

#[test]
fn rejects_a_label_shared_by_multiple_candidates_even_if_only_one_is_eligible() {
    let f = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let valid_cwd = tempfile::tempdir().unwrap();
    let name = "private-ambiguous.pdf";
    let folder = f.path().join(CONTROL_FOLDER);
    fs::create_dir(&folder).unwrap();
    let eml = folder.join(CONTROL_MAIL);
    labels(
        &folder,
        json!({"intakes": [{"file": CONTROL_MAIL, "documents": [
            document("other.pdf"), document(name)
        ]}]}),
    );
    fs::write(
        &eml,
        multipart(&[
            ("application/pdf", Some(name)),
            ("image/png", Some("tiny.png")),
        ]),
    )
    .unwrap();
    reports(
        valid_cwd.path(),
        eval(valid_cwd.path()).arg(&folder).output().unwrap(),
    );

    fs::write(
        &eml,
        multipart(&[("application/pdf", Some(name)), ("image/png", Some(name))]),
    )
    .unwrap();
    let stderr = fixture_refusal(&folder, cwd.path());
    assert!(!stderr.contains(name), "{stderr}");
    assert!(
        stderr.contains(r"fixtures\n\u{1b}/one\n\u{1b}.eml")
            && stderr.contains("Document 2: ambiguous label: multiple MIME candidates"),
        "{stderr}"
    );
}

#[test]
fn refuses_unreadable_ignore_guard() {
    let folder = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    private_io_fixture(folder.path(), "one.eml");
    let results = cwd.path().join("eval-results");
    fs::create_dir(&results).unwrap();
    fs::set_permissions(&results, fs::Permissions::from_mode(0o755)).unwrap();
    let ignore = results.join(".gitignore");
    fs::write(&ignore, "*\n").unwrap();
    fs::set_permissions(&ignore, fs::Permissions::from_mode(0o000)).unwrap();

    let output = fs::File::open(&ignore)
        .is_err()
        .then(|| eval(cwd.path()).arg(folder.path()).output());
    let permissions = fs::metadata(&ignore).map(|metadata| metadata.permissions().mode());
    fs::set_permissions(&ignore, fs::Permissions::from_mode(0o644)).unwrap();

    let Some(output) = output else {
        eprintln!("Skipping unreadable ignore guard: runner can open a mode-0000 file");
        return;
    };
    let stderr = failure_stderr(output.unwrap());
    assert!(stderr.contains("Permission denied"), "{stderr:?}");
    assert_eq!(permissions.unwrap() & 0o777, 0o000);
    assert_eq!(fs::read(&ignore).unwrap(), b"*\n");
    let entries: Vec<_> = fs::read_dir(results)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, [".gitignore"]);
}

#[test]
fn refuses_nonwritable_results_with_or_without_a_guard() {
    let folder = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    private_io_fixture(folder.path(), "one.eml");
    let results = cwd.path().join("eval-results");
    fs::create_dir(&results).unwrap();
    let ignore = results.join(".gitignore");
    let probe_path = results.join("write-probe");

    for guarded in [false, true] {
        if guarded {
            fs::write(&ignore, b"*\n").unwrap();
            fs::set_permissions(&ignore, fs::Permissions::from_mode(0o644)).unwrap();
        }
        fs::set_permissions(&results, fs::Permissions::from_mode(0o500)).unwrap();
        let probe = fs::create_dir(&probe_path);
        let output = probe
            .is_err()
            .then(|| eval(cwd.path()).arg(folder.path()).output());
        let permissions = fs::metadata(&results).map(|metadata| metadata.permissions().mode());
        fs::set_permissions(&results, fs::Permissions::from_mode(0o700)).unwrap();

        let Some(output) = output else {
            fs::remove_dir(probe_path).unwrap();
            eprintln!("Skipping nonwritable results: runner can write to a mode-0500 directory");
            return;
        };
        assert_eq!(
            probe.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        let stderr = failure_stderr(output.unwrap());
        assert!(stderr.contains("Permission denied"), "{stderr:?}");
        assert!(!stderr.contains("private-attachment.pdf"), "{stderr:?}");
        assert!(!stderr.contains("private-label.pdf"), "{stderr:?}");
        assert_eq!(permissions.unwrap() & 0o777, 0o500);
        let entries: Vec<_> = fs::read_dir(&results)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        if guarded {
            assert_eq!(entries, [".gitignore"]);
            assert_eq!(mode(&ignore), 0o644);
            assert_eq!(fs::read(&ignore).unwrap(), b"*\n");
        } else {
            assert!(entries.is_empty(), "{entries:?}");
        }
    }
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
    fs::set_permissions(&results, fs::Permissions::from_mode(0o775)).unwrap();
    refused();
    assert_eq!(fs::read_dir(&results).unwrap().count(), 0);
    assert_eq!(
        fs::metadata(&results).unwrap().permissions().mode() & 0o777,
        0o775
    );
    fs::set_permissions(&results, fs::Permissions::from_mode(0o755)).unwrap();

    let target = other.path().join("guard");
    fs::write(&target, "*\n").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
    symlink(&target, &ignore).unwrap();
    refused();
    assert_eq!(fs::read_link(&ignore).unwrap(), target);
    assert_eq!(fs::read_to_string(target).unwrap(), "*\n");
    assert_eq!(fs::read_dir(&results).unwrap().count(), 1);
    fs::remove_file(&ignore).unwrap();

    for (mode, content) in [
        (0o664, "*\n"),
        (0o644, "keep this\n"),
        (0o644, "x\n"),
        (0o644, ""),
    ] {
        fs::write(&ignore, content).unwrap();
        fs::set_permissions(&ignore, fs::Permissions::from_mode(mode)).unwrap();
        refused();
        assert_eq!(fs::read_to_string(&ignore).unwrap(), content);
        assert_eq!(
            fs::metadata(&ignore).unwrap().permissions().mode() & 0o777,
            mode
        );
        assert_eq!(fs::read_dir(&results).unwrap().count(), 1);
    }
}
