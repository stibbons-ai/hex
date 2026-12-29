use std::path::Path;

mod git_env;

fn git(args: &[&str], code: i32) -> Vec<u8> {
    let cwd = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = git_env::command(&cwd).args(args).output().unwrap();
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    output.stdout
}

#[test]
fn fixture_guard_git_commands_ignore_repository_environment() {
    git_env::assert_git_isolated("ignores_fixtures_and_results_except_the_flat_synthetic_set");
}

#[test]
fn ignores_fixtures_and_results_except_the_flat_synthetic_set() {
    let ignored = [
        "sample.eml",
        "Export/Rechnung.EmL",
        "expected.json",
        "private/expected.json",
        "eval/fixtures/private/notes.md",
        "eval/fixtures/real/scan.pdf",
        "eval/fixtures/synthetic/sub/sample.eml",
        "eval/fixtures/synthetic/sub/expected.json",
        "eval-results/run/report.json",
        "elsewhere/eval-results/run/report.md",
    ];
    let mut args = vec!["check-ignore", "--no-index", "--"];
    args.extend(ignored);
    assert_eq!(
        git(&args, 0),
        format!("{}\n", ignored.join("\n")).as_bytes()
    );

    let allowed = [
        "eval/fixtures/synthetic/new.eml",
        "eval/fixtures/synthetic/expected.json",
    ];
    args.truncate(3);
    args.extend(allowed);
    assert!(git(&args, 1).is_empty());
}

#[test]
fn tracks_fixture_files_only_directly_in_the_synthetic_folder() {
    let tracked = git(&["ls-files", "-z"], 0);
    let mut has_labels = false;
    let mut has_intake = false;
    for path in tracked.split(|b| *b == 0) {
        let file = path.rsplit(|b| *b == b'/').next().unwrap();
        let labels = file == b"expected.json";
        let intake = file
            .last_chunk::<4>()
            .is_some_and(|ext| ext.eq_ignore_ascii_case(b".eml"));
        if labels || intake {
            assert_eq!(
                path.strip_prefix(b"eval/fixtures/synthetic/"),
                Some(file),
                "tracked fixture outside the flat synthetic set: {:?}",
                String::from_utf8_lossy(path)
            );
        }
        has_labels |= labels;
        has_intake |= intake;
    }
    assert!(has_labels && has_intake);
}
