//! What a Git command with a credential may show: a path, and never the credential.
//!
//! The helper itself is the service binary, so `services/vault/tests/credential_helper.rs` tests it
//! with the real Git.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "assertions in a test binary"
)]

mod support;

use std::path::PathBuf;

use ratatoskr_vault_gitrunner::{
    Credentials, GitOperation, GitRunner, RunConfig, SourceUrl, Subcommand,
};

#[tokio::test]
async fn secret_material_absent_from_argv_and_environment() {
    let root = support::TempRoot::new("cred-struct");
    support::instruct_probe(root.path(), "mode: argv-env\n");

    let username = "vault-operator";
    let password = "s3cr3t-P4ss-with spaces-and-\u{00e9}";
    let source = SourceUrl::parse("https://example.com/repo.git").expect("fixture URL must parse");
    let operation = GitOperation::fetch_all(&source).with_credentials(Credentials {
        username: username.to_owned(),
        password: password.to_owned(),
    });

    let runner = GitRunner::new(RunConfig {
        git_binary: support::probe_exe(),
        allowed: vec![Subcommand::Fetch],
        working_directory: root.path().to_path_buf(),
        run_home: root.path().join("home"),
        deadline: std::time::Duration::from_secs(10),
        stdout_cap_bytes: 256 * 1024,
        stderr_cap_bytes: 128 * 1024,
        credential_helper: PathBuf::from("/opt/vault/bin/ratatoskr-vault"),
    });

    // Structural half: the audit preview must wire the helper through ARGV words, never through
    // the environment, and the placeholder - not the secret - stands in for the file.
    let words: Vec<String> = runner
        .command_preview(&operation)
        .iter()
        .map(|word| word.to_string_lossy().into_owned())
        .collect();
    let joined = words.join("\u{1f}");
    assert!(
        joined.contains("credential.https://example.com.helper="),
        "the helper must answer for the host of the source only: {words:?}"
    );
    assert!(
        joined.contains("<staged-secret>"),
        "the staged-secret placeholder is missing from the command vector: {words:?}"
    );

    // Behavioral half: the child sees neither credential byte anywhere it could look.
    let outcome = runner
        .run(
            &GitOperation::fetch_all(&source).with_credentials(Credentials {
                username: username.to_owned(),
                password: password.to_owned(),
            }),
        )
        .await
        .expect("the probe must run");
    let seen = String::from_utf8_lossy(&outcome.stdout);
    assert!(
        !seen.contains(username) && !seen.contains(password),
        "credential material reached the child process:\n{seen}"
    );
}

#[tokio::test]
async fn leaked_secret_is_redacted_from_output() {
    let root = support::TempRoot::new("cred-redact");
    let username = "vault-operator";
    let password = "leaked-P4ss-\u{00e9}cho";
    support::instruct_probe(
        root.path(),
        &format!("mode: emit\nstream: both\ntext: prefix {username} middle {password} suffix\n"),
    );

    let source = SourceUrl::parse("https://example.com/repo.git").expect("fixture URL must parse");
    let runner = GitRunner::new(RunConfig {
        git_binary: support::probe_exe(),
        allowed: vec![Subcommand::Fetch],
        working_directory: root.path().to_path_buf(),
        run_home: root.path().join("home"),
        deadline: std::time::Duration::from_secs(10),
        stdout_cap_bytes: 256 * 1024,
        stderr_cap_bytes: 128 * 1024,
        credential_helper: root.path().join("no-helper"),
    });

    let outcome = runner
        .run(
            &GitOperation::fetch_all(&source).with_credentials(Credentials {
                username: username.to_owned(),
                password: password.to_owned(),
            }),
        )
        .await
        .expect("the echo run must complete");

    for (name, stream) in [("stdout", &outcome.stdout), ("stderr", &outcome.stderr)] {
        let text = String::from_utf8_lossy(stream);
        assert!(
            text.contains("[redacted]"),
            "{name} lost the redaction placeholder: {text}"
        );
        assert!(
            !text.contains(username) && !text.contains(password),
            "{name} still carries raw credential material: {text}"
        );
    }
}
