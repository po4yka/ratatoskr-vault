//! The object ids that `rev-list` reads from its stdin.

#![allow(clippy::expect_used, reason = "assertions in a test binary")]

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use ratatoskr_vault_gitrunner::{GitOperation, GitRunner, RunConfig, Subcommand};

mod support;

/// Git also reads options and expressions from there.
#[test]
fn only_full_object_ids_reach_git() {
    let id = "0123456789abcdef0123456789abcdef01234567";
    assert!(GitOperation::first_commits([id]).is_some());
    for word in [
        "--all",
        "main",
        "",
        "0123456",
        &id.to_uppercase(),
        &format!("^{id}"),
    ] {
        assert!(GitOperation::first_commits([id, word]).is_none(), "{word}");
    }
    assert!(GitOperation::first_commits([]).is_none());
}

/// The list is longer than a pipe holds, and Git answers only after its end.
#[tokio::test]
async fn a_long_list_reaches_git_as_a_whole() {
    let root = support::TempRoot::new("first-commits");
    let git = |arguments: &[&str]| {
        let output = Command::new("/usr/bin/git")
            .current_dir(root.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(arguments)
            .output()
            .expect("the fixture Git runs");
        assert!(output.status.success());
        String::from_utf8(output.stdout)
            .expect("text")
            .trim()
            .to_owned()
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "first"]);
    let first = git(&["rev-parse", "HEAD"]);
    git(&["commit", "-q", "--allow-empty", "-m", "second"]);
    let second = git(&["rev-parse", "HEAD"]);
    let runner = GitRunner::new(RunConfig {
        git_binary: PathBuf::from("/usr/bin/git"),
        allowed: vec![Subcommand::RevList],
        working_directory: root.path().to_path_buf(),
        run_home: root.path().join("home"),
        deadline: Duration::from_secs(10),
        stdout_cap_bytes: 1024,
        stderr_cap_bytes: 1024,
        credential_helper: PathBuf::from("/usr/bin/false"),
    });
    let ids = std::iter::repeat_n(second.as_str(), 5000);
    let operation = GitOperation::first_commits(ids).expect("the ids are full");
    let outcome = runner.run(&operation).await.expect("Git ends");
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(String::from_utf8_lossy(&outcome.stdout).trim(), first);
}
