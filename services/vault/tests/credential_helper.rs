//! `ratatoskr-vault git-credential`, the helper that hands the token to Git.
//!
//! The real Git starts the built binary here, so the test covers the words that Vault gives to Git
//! and the way in which Git runs them.

#![allow(clippy::expect_used, reason = "assertions in a test binary")]

use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use ratatoskr_vault_gitrunner::{
    Credentials, GitOperation, GitRunner, RunConfig, SourceUrl, Subcommand,
};
use uuid::Uuid;

const TOKEN: &str = "fixture-token-7f3a";

fn scratch() -> PathBuf {
    let root = std::env::temp_dir().join(format!("vault-helper-{}", Uuid::now_v7()));
    std::fs::create_dir(&root).expect("a scratch directory");
    root
}

fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ratatoskr-vault"))
}

/// A Git that keeps its configuration words and asks for the login of `example.com` instead of
/// fetching. It writes down what it was started with and what the real Git ran.
fn asking_git(root: &Path) -> PathBuf {
    let script = root.join("git");
    std::fs::write(
        &script,
        "#!/bin/sh\n\
         echo \"$*\" > \"$0.argv\"\n\
         env > \"$0.env\"\n\
         left=$#; keep=yes\n\
         while [ $left -gt 0 ]; do\n\
           [ \"$1\" = fetch ] && keep=no\n\
           [ $keep = yes ] && set -- \"$@\" \"$1\"\n\
           shift; left=$((left - 1))\n\
         done\n\
         printf 'protocol=https\\nhost=example.com\\n\\n' |\n\
           GIT_TRACE=\"$0.trace\" /usr/bin/git \"$@\" credential fill > \"$0.answer\"\n\
         cat \"$0.answer\"\n",
    )
    .expect("the script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("its mode");
    script
}

fn runner(root: &Path, helper: PathBuf) -> GitRunner {
    GitRunner::new(RunConfig {
        git_binary: asking_git(root),
        allowed: vec![Subcommand::Fetch],
        working_directory: root.to_path_buf(),
        run_home: root.join("home"),
        deadline: Duration::from_secs(20),
        stdout_cap_bytes: 64 * 1024,
        stderr_cap_bytes: 64 * 1024,
        credential_helper: helper,
    })
}

fn private_fetch() -> GitOperation {
    let source = SourceUrl::parse("https://example.com/acme/widget.git").expect("an address");
    GitOperation::fetch_all(&source).with_credentials(Credentials {
        username: "x-access-token".to_owned(),
        password: TOKEN.to_owned(),
    })
}

#[tokio::test]
async fn git_gets_the_token_from_the_service_binary_and_nobody_else_sees_it() {
    let root = scratch();
    let outcome = runner(&root, binary())
        .run(&private_fetch())
        .await
        .expect("Git ends");
    let read = |name: &str| std::fs::read_to_string(root.join(name)).expect(name);
    let answer = read("git.answer");
    assert!(answer.contains("username=x-access-token\n"), "{answer}");
    assert!(answer.contains(&format!("password={TOKEN}\n")), "{answer}");

    let trace = read("git.trace");
    assert!(
        trace.contains("ratatoskr-vault git-credential /"),
        "Git ran the service binary: {trace}"
    );
    for (place, text) in [
        ("the arguments of Git", read("git.argv")),
        ("the environment of Git", read("git.env")),
        ("the arguments of the helper", trace),
        (
            "the captured output",
            String::from_utf8_lossy(&outcome.stdout).into_owned(),
        ),
        (
            "the captured errors",
            String::from_utf8_lossy(&outcome.stderr).into_owned(),
        ),
    ] {
        assert!(!text.contains(TOKEN), "{place}: {text}");
    }
    assert!(
        String::from_utf8_lossy(&outcome.stdout).contains("[redacted]"),
        "the answer was in the output, so the redaction is what removed it"
    );
    let left = std::fs::read_dir(root.join("home"))
        .expect("the run home")
        .count();
    assert_eq!(left, 0, "no secret file stays");
    std::fs::remove_dir_all(root).expect("cleanup");
}

/// Git runs the helper through a shell. A replaced binary, for example, is called
/// `/usr/local/bin/ratatoskr-vault (deleted)`.
#[tokio::test]
async fn a_path_that_a_shell_reads_differently_never_reaches_git() {
    let root = scratch();
    for name in ["vault (deleted)", "vault;id", "$(id)", "vault'"] {
        let refused = runner(&root, root.join(name)).run(&private_fetch()).await;
        assert!(refused.is_err(), "{name}");
    }
    assert!(!root.join("git.argv").exists(), "Git did not start");

    let spaced = root.join("work root");
    std::fs::create_dir(&spaced).expect("a directory");
    let refused = runner(&spaced, binary()).run(&private_fetch()).await;
    assert!(refused.is_err(), "the secret file has a space in its path");
    assert!(!spaced.join("git.argv").exists(), "Git did not start");
    std::fs::remove_dir_all(root).expect("cleanup");
}

fn helper(words: &[&str]) -> Output {
    let mut child = Command::new(binary())
        .arg("git-credential")
        .args(words)
        // The service refuses this variable. The helper reads no configuration.
        .env("RATATOSKR__NO_SUCH_SETTING", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the binary starts");
    let mut stdin = child.stdin.take().expect("its input");
    // A helper that refuses its arguments does not read the question.
    let _ignored = stdin.write_all(b"protocol=https\nhost=example.com\n\n");
    drop(stdin);
    child.wait_with_output().expect("the binary ends")
}

#[test]
fn the_helper_answers_a_question_only() {
    let root = scratch();
    let secret = root.join("secret");
    std::fs::write(&secret, format!("username=u\npassword={TOKEN}\n")).expect("a secret");
    let secret = secret.to_str().expect("a plain path");

    let answer = helper(&[secret, "get"]);
    assert!(answer.status.success());
    let text = String::from_utf8_lossy(&answer.stdout);
    assert_eq!(text, format!("username=u\npassword={TOKEN}\n"));
    // Git tells every helper whether the login worked.
    for told in ["store", "erase"] {
        let answer = helper(&[secret, told]);
        assert!(answer.status.success(), "{told}");
        assert_eq!(answer.stdout, b"", "{told}");
    }
    for words in [&["/nonexistent/secret", "get"][..], &[secret], &[]] {
        let refused = helper(words);
        assert!(!refused.status.success(), "{words:?}");
        assert_eq!(refused.stdout, b"", "{words:?}");
    }
    std::fs::remove_dir_all(root).expect("cleanup");
}
