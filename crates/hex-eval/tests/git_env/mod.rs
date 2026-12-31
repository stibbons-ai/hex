use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;

pub fn command(cwd: &Path) -> Command {
    static LOCAL_VARS: LazyLock<String> = LazyLock::new(|| {
        let output = Command::new("git")
            .args(["rev-parse", "--local-env-vars"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    });
    let mut command = Command::new("git");
    command.current_dir(cwd);
    for name in LOCAL_VARS.lines() {
        command.env_remove(name);
    }
    command
}

pub fn assert_git_isolated(test: &str) {
    let foreign = tempfile::tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test])
        .env("GIT_DIR", foreign.path())
        .env("GIT_WORK_TREE", foreign.path())
        .env("GIT_COMMON_DIR", foreign.path())
        .env("GIT_INDEX_FILE", foreign.path().join("index"))
        .output()
        .unwrap();
    assert!(
        output.status.success()
            && String::from_utf8_lossy(&output.stdout)
                .lines()
                .any(|line| line.starts_with("test result: ok. 1 passed;")),
        "{output:?}"
    );
    assert_eq!(fs::read_dir(foreign.path()).unwrap().count(), 0);
}
