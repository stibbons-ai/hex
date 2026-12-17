//! Runs the built binary under both roots: the awaited startup decides the outcome or stops the run.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// 2026-11-30T23:30:00Z.
const RECEIVED: &str = "1796081400";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../fixtures")
        .join(name)
}

fn run(root: &str, settings: &Path, log: &Path) -> Output {
    let _ = fs::remove_file(log);
    let document = format!("{}@{RECEIVED}", fixture("undated.txt").display());
    Command::new(env!("CARGO_BIN_EXE_composition-spike"))
        .args([
            root.as_ref(),
            settings.as_os_str(),
            log.as_os_str(),
            document.as_ref(),
        ])
        .output()
        .unwrap()
}

#[test]
fn awaited_settings_decide_the_fallback_month_under_both_roots() {
    let log = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cli-settings.log");
    for root in ["explicit", "shaku"] {
        for (settings, expected) in [("utc.toml", "2026-11"), ("utc-plus-1.toml", "2026-12")] {
            let output = run(root, &fixture(settings), &log);

            assert!(output.status.success(), "{root} {settings}: {output:?}");
            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                format!("undated.txt -> {expected} (received date)\n"),
                "{root} {settings}"
            );
            assert_eq!(
                fs::read_to_string(&log).unwrap(),
                format!("undated.txt {expected}\n")
            );
        }
    }
}

#[test]
fn unopenable_fallback_log_fails_the_fallback_under_both_roots() {
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    // A regular file as the log's parent directory: opening fails regardless of permissions.
    let parent = tmp.join("cli-not-a-directory");
    fs::write(&parent, "").unwrap();
    for root in ["explicit", "shaku"] {
        let output = run(root, &fixture("utc.toml"), &parent.join("fallback.log"));

        assert!(output.status.success(), "{root}: {output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "undated.txt failed: fallback not recorded\n",
            "{root}"
        );
        assert!(output.stderr.is_empty(), "{root}");
    }
}

#[test]
fn failed_startup_stops_both_roots_before_filing() {
    let log = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cli-startup.log");
    for root in ["explicit", "shaku"] {
        for (settings, message) in [
            (
                fixture("missing.toml"),
                "startup failed: settings unreadable\n",
            ),
            (
                fixture("invalid.toml"),
                "startup failed: settings invalid\n",
            ),
        ] {
            let output = run(root, &settings, &log);

            assert_eq!(output.status.code(), Some(1), "{root}: {output:?}");
            assert_eq!(String::from_utf8(output.stderr).unwrap(), message, "{root}");
            assert!(output.stdout.is_empty(), "{root}");
            assert!(!log.exists(), "{root}: filed despite failed startup");
        }
    }
}
