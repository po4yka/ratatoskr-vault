//! Vault's confined execution of the system Git binary.
//!
//! Every Git process Vault ever starts goes through this crate. The design goals, in order:
//!
//! 1. **No shell.** Commands are typed argument vectors against a closed subcommand
//!    allowlist; URLs and paths flow through validated wrappers or the request is refused before
//!    any process exists. Git itself starts the credential helper through `/bin/sh`, so that line
//!    holds plain words only.
//! 2. **Confinement.** Filesystem destinations resolve, at use time, inside a Vault-owned root;
//!    intermediate symlinks leaving the root are refused; mirror paths derive from internal
//!    identifiers only.
//! 3. **Hardening.** Children get a constructed environment (no inheritance), system and global
//!    Git configuration excluded, prompting and askpass disabled, hooks pointed at a non-directory.
//! 4. **Bounds.** Wall-clock deadlines and per-stream output caps on every invocation; overruns
//!    kill the child's whole process group and are reported as typed errors.
//! 5. **Secrets out of band.** Credential material reaches Git only through the credential-helper
//!    contract backed by an owner-only file in an owner-only run directory; captured output is
//!    redacted before it leaves this crate.
//!
//! The hostile-repository test suite under `tests/` proves each property against generated,
//! deterministic fixtures.

pub mod command;
pub mod confine;
mod credentials;
pub mod env;
pub mod error;
pub mod helper;
pub mod lfs;
pub mod outcome;
mod spawn;
pub mod url;
pub mod wiki;

pub use command::{GitOperation, Subcommand};
pub use confine::ConfinedPath;
pub use credentials::Credentials;
pub use error::GitRunnerError;
pub use lfs::{LfsOperation, LfsRunConfig, LfsRunner, LfsRunnerError, LfsTransferMode};
pub use outcome::{RemoteFailure, RunOutcome};
pub use url::SourceUrl;
pub use wiki::WikiProbeResult;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;

/// Safe `-c key=value` overrides prepended to every invocation so repository-local
/// configuration can never re-enable what Vault disables.
///
/// - `core.hooksPath=/dev/null` — `/dev/null` is not a directory, so every hook lookup fails
///   closed regardless of what the repository or any template configured;
/// - `core.hooksPath` beats repo config because `-c` has the highest precedence below forced
///   command-line flags;
/// - `http.lowSpeed*` ends a transfer that moved less than 1000 bytes per second for 2 minutes, so
///   a dead connection does not hold its place until the limit of the whole command;
/// - `*.autoDetach=false` keeps the `gc` that a fetch starts inside the command. A detached one
///   leaves the process group, escapes the limits, and rewrites packs while a later check reads
///   them.
const SAFE_CONFIG_WORDS: [&str; 10] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "http.lowSpeedLimit=1000",
    "-c",
    "http.lowSpeedTime=120",
    "-c",
    "gc.autoDetach=false",
    "-c",
    "maintenance.autoDetach=false",
];

/// Enough output for the refs of a large mirror: about 100 bytes for each of 600 000 refs. A
/// mirror of a GitHub repository also holds two refs for each pull request.
pub const REF_LIST_CAP_BYTES: usize = 64 * 1024 * 1024;

/// The slowest rate at which a command may still be useful work: 1 MiB per second.
const FLOOR_BYTES_PER_SECOND: u64 = 1024 * 1024;

/// The wall-clock limit of a Git command that works on `bytes` of repository data.
///
/// 10 minutes plus the time for the data at 1 MiB per second. The rate is far below what the
/// disk, one core of the host or a home connection reaches, so only a command that hangs meets
/// the limit, and a small repository that hangs gives its place back within minutes.
#[must_use]
pub const fn time_limit_for(bytes: u64) -> std::time::Duration {
    std::time::Duration::from_secs(600 + bytes / FLOOR_BYTES_PER_SECOND)
}

/// Static configuration for one runner instance.
///
/// Everything here is trusted operator input: the Git binary location and which subcommands this
/// instance may run. Runtime per-request data (URLs, paths) is validated separately.
#[derive(Debug, Clone)]
pub struct RunConfig {
    /// Path to the trusted system Git binary.
    pub git_binary: PathBuf,
    /// The subcommands this runner instance is allowed to execute.
    pub allowed: Vec<Subcommand>,
    /// The working directory every invocation starts in (a confined Vault-owned path).
    pub working_directory: PathBuf,
    /// The per-run home directory handed to children as `HOME` (inside Vault confinement).
    pub run_home: PathBuf,
    /// The wall-clock deadline for every invocation.
    pub deadline: std::time::Duration,
    /// Retained stdout limit for every invocation.
    pub stdout_cap_bytes: usize,
    /// Retained stderr limit for every invocation.
    pub stderr_cap_bytes: usize,
    /// The absolute path of the service binary, which Git starts as `<path> git-credential <file>`
    /// to ask for the credential ([`helper`]).
    pub credential_helper: PathBuf,
}

/// Executes allowlisted Git commands as confined subprocesses.
#[derive(Debug, Clone)]
pub struct GitRunner {
    config: RunConfig,
    denied_roots: Vec<PathBuf>,
}

impl GitRunner {
    /// Creates a runner from its static configuration.
    #[must_use]
    pub const fn new(config: RunConfig) -> Self {
        Self {
            config,
            denied_roots: Vec::new(),
        }
    }

    /// Adds roots that no operation argument may read or write.
    #[must_use]
    pub fn with_denied_roots(mut self, denied_roots: Vec<PathBuf>) -> Self {
        self.denied_roots = denied_roots;
        self
    }

    /// The exact argument vector this runner would execute for `op`.
    ///
    /// An audit surface: redacted logging and tests read it instead of guessing. When the
    /// operation carries credentials, the credential words appear with a `<staged-secret>`
    /// placeholder where run time substitutes the per-operation secret file path.
    #[must_use]
    pub fn command_preview(&self, op: &GitOperation) -> Vec<std::ffi::OsString> {
        Self::command_words(self.config.credential_helper.as_path(), op, None)
    }

    /// Builds the full argument vector: safe config overrides, then optional credential-helper
    /// wiring, then the subcommand and its typed arguments.
    ///
    /// The helper value is a single `-c credential.<origin>.helper=<helper> git-credential
    /// <secret-file>` pair. Git gives that line to `/bin/sh`, so [`Self::run`] refuses a path that a
    /// shell does not read as one plain word. `staged_secret` is `None` for previews (placeholder
    /// substituted) and the real owner-only file at run time.
    fn command_words(
        service: &Path,
        op: &GitOperation,
        staged_secret: Option<&Path>,
    ) -> Vec<std::ffi::OsString> {
        let mut words: Vec<std::ffi::OsString> = SAFE_CONFIG_WORDS
            .iter()
            .map(std::ffi::OsString::from)
            .collect();

        if op.credentials().is_some() {
            let secret = staged_secret.map_or_else(
                || std::ffi::OsString::from("<staged-secret>"),
                |path| path.as_os_str().to_os_string(),
            );
            // Scoped to the host of the source: after a redirect Git asks for another host, and
            // the helper must not answer.
            let scope = op.source().map_or_else(
                || "credential.helper=".to_owned(),
                |source| format!("credential.{}.helper=", source.origin()),
            );
            let mut helper_value = std::ffi::OsString::from(scope);
            helper_value.push(service);
            helper_value.push(format!(" {} ", helper::HELPER_COMMAND));
            helper_value.push(secret);
            words.push(std::ffi::OsString::from("-c"));
            words.push(helper_value);
        }

        words.push(std::ffi::OsString::from(op.subcommand().as_str()));
        words.extend(op.arguments().iter().cloned());
        words
    }

    /// Runs one allowlisted Git operation to completion.
    ///
    /// # Errors
    ///
    /// Returns [`GitRunnerError::DisallowedSubcommand`] when the configuration does not enable
    /// the operation's subcommand, [`GitRunnerError::CredentialWriteFailed`] when credential
    /// staging fails, and [`GitRunnerError::SpawnFailed`] when the binary cannot be started.
    #[expect(
        clippy::too_many_lines,
        reason = "the spawn loop concentrates every process-handling decision in one auditable place"
    )]
    pub async fn run(&self, op: &GitOperation) -> Result<RunOutcome, GitRunnerError> {
        if !self.config.allowed.contains(&op.subcommand()) {
            return Err(GitRunnerError::DisallowedSubcommand {
                requested: op.subcommand().as_str().to_owned(),
            });
        }
        self.refuse_denied_paths(op)?;

        // HOME must exist before the child starts; Git only reads it, but a missing home makes
        // some helpers misbehave. Created best-effort inside confinement, owner-only from the
        // moment it exists because this same directory goes on to hold staged credential
        // material for operations that carry credentials.
        let _ignored = credentials::create_private_dir_all(&self.config.run_home);

        // Credential staging happens before anything else that can fail differently, so the
        // cleanup guard covers every later path by construction.
        let staged = match op.credentials() {
            Some(credentials) => Some(credentials::prepare_secret_file(
                &self.config.run_home,
                credentials,
            )?),
            None => None,
        };
        let _cleanup = credentials::SecretCleanup(staged.clone());
        if let Some(secret) = &staged
            && ![secret, &self.config.credential_helper]
                .into_iter()
                .all(|path| helper::is_plain_path(path))
        {
            return Err(GitRunnerError::CredentialWriteFailed {
                reason: "the path of the service or of the secret file is not a plain word for a \
                         shell"
                    .to_owned(),
            });
        }

        let words = Self::command_words(
            self.config.credential_helper.as_path(),
            op,
            staged.as_deref(),
        );
        let mut command = Command::new(&self.config.git_binary);
        for word in words {
            command.arg(word);
        }
        let environment = env::child_environment(
            self.config
                .git_binary
                .parent()
                .unwrap_or(Path::new("/usr/bin")),
            &self.config.run_home,
            op.source().map_or("file", SourceUrl::transport),
        );

        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .current_dir(&self.config.working_directory)
            .env_clear()
            .envs(&environment)
            .kill_on_drop(true);

        #[cfg(unix)]
        command.process_group(0);

        let mut child = command
            .spawn()
            .map_err(|source| GitRunnerError::SpawnFailed { source })?;
        let pid = child.id();
        let started = std::time::Instant::now();
        // Armed for the whole call: a completed run finds an empty group, a cancelled future
        // still kills every descendant.
        let _group_guard = spawn::GroupGuard(pid);

        // Held open so children that read stdin block instead of seeing EOF and exiting; the
        // guard drops it after the wait below.
        let mut stdin_hold = child.stdin.take();
        if !op.input().is_empty()
            && let Some(mut stdin) = stdin_hold.take()
        {
            // The end of the task closes the pipe. A child that is gone ends the write.
            let input = op.input().to_vec();
            tokio::spawn(async move {
                let _ignored = tokio::io::AsyncWriteExt::write_all(&mut stdin, &input).await;
            });
        }

        let stdout_pipe = spawn::boxed_reader(child.stdout.take());
        let stderr_pipe = spawn::boxed_reader(child.stderr.take());
        let stdout_reader = tokio::spawn(spawn::read_capped(
            stdout_pipe,
            self.config.stdout_cap_bytes,
        ));
        let stderr_reader = tokio::spawn(spawn::read_capped(
            stderr_pipe,
            self.config.stderr_cap_bytes,
        ));

        let waited = tokio::time::timeout(self.config.deadline, child.wait()).await;

        match waited {
            Err(_elapsed) => {
                spawn::kill_group(pid);
                // Reap so the killed child cannot linger as a zombie.
                let _reaped = child.wait().await;
                Err(GitRunnerError::Timeout {
                    deadline: self.config.deadline,
                })
            }
            Ok(Err(source)) => Err(GitRunnerError::SpawnFailed { source }),
            Ok(Ok(status)) => {
                let reader_failed = || GitRunnerError::SpawnFailed {
                    source: std::io::Error::other("stream reader task failed"),
                };
                let (stdout, stdout_overflow) = stdout_reader.await.map_err(|_| reader_failed())?;
                let (stderr, stderr_overflow) = stderr_reader.await.map_err(|_| reader_failed())?;
                if stdout_overflow || stderr_overflow {
                    // The writer may still be alive trying to push bytes; end it and its group.
                    spawn::kill_group(pid);
                    let _reaped = child.wait().await;
                    let (stream, retained) = if stdout_overflow {
                        (outcome::Stream::Stdout, stdout.len())
                    } else {
                        (outcome::Stream::Stderr, stderr.len())
                    };
                    return Err(GitRunnerError::OutputLimitExceeded { stream, retained });
                }
                // Redact once, use everywhere: streams and excerpts both leave the crate.
                let secrets = op
                    .credentials()
                    .map_or_default(credentials::Credentials::secret_bytes);
                let stdout = outcome::redact_secrets(stdout, &secrets);
                let stderr = outcome::redact_secrets(stderr, &secrets);

                // A failing integrity tool is structurally non-retryable to success; it must
                // never surface as a plain exit code a caller could ignore. Operation-level
                // failure mapping widens with the mirror lifecycle.
                if status.code().is_some_and(|code| code != 0)
                    && op.subcommand() == Subcommand::Fsck
                {
                    return Err(GitRunnerError::IntegrityCheckFailed {
                        tool: "fsck",
                        excerpt: outcome::bounded_excerpt(&stderr, 512),
                    });
                }

                Ok(RunOutcome {
                    exit_code: status.code().unwrap_or(-1),
                    stdout,
                    stderr,
                    stdout_truncated: stdout_overflow,
                    stderr_truncated: stderr_overflow,
                    duration: started.elapsed(),
                })
            }
        }
    }

    fn refuse_denied_paths(&self, op: &GitOperation) -> Result<(), GitRunnerError> {
        for argument in op.arguments() {
            let candidate = Path::new(argument);
            if !candidate.is_absolute() {
                continue;
            }
            let resolved_candidate = candidate
                .canonicalize()
                .unwrap_or_else(|_| candidate.to_path_buf());
            for denied_root in &self.denied_roots {
                let resolved_denied = denied_root
                    .canonicalize()
                    .unwrap_or_else(|_| denied_root.clone());
                if resolved_candidate.starts_with(&resolved_denied) {
                    return Err(GitRunnerError::PathOutsideConfinement {
                        reason: "operation path resolves inside a denied root".to_owned(),
                    });
                }
            }
        }
        Ok(())
    }
}
