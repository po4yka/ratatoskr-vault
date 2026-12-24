//! The Git calls of one mirror run: the time limit, the byte limit and the class of a failure.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ratatoskr_vault_core::error::FailureClass;
use ratatoskr_vault_core::mirror::{MirrorOperation, MirrorResult};
use ratatoskr_vault_gitrunner::{
    GitOperation, GitRunner, GitRunnerError, REF_LIST_CAP_BYTES, RemoteFailure, RunConfig,
    RunOutcome, SourceUrl, Subcommand, time_limit_for,
};

use super::{MirrorLifecycle, MirrorRequest};

/// How often a clone or a fetch is measured against its reservation.
const MEASURE_EVERY: Duration = Duration::from_secs(2);

type Cancellation = tokio::sync::watch::Receiver<bool>;

/// Why a Git call gave no answer.
#[derive(Debug, Clone, Copy)]
pub(super) enum GitCallFailure {
    /// The caller cancelled the run.
    Cancelled,
    /// The directory grew over the reservation of the run.
    OverBudget,
    /// The fetch brought everything but the refs whose names a deleted ref blocks.
    RefsBlocked,
    /// The call failed for this reason.
    Failed(FailureClass),
}

impl GitCallFailure {
    pub(super) const fn result(self, operation: MirrorOperation) -> MirrorResult {
        match self {
            Self::Cancelled => MirrorResult::Interrupted {
                checkpoint: operation.checkpoint(),
            },
            Self::OverBudget => MirrorResult::QuotaRefused,
            Self::RefsBlocked => MirrorResult::Failed {
                failure: FailureClass::RemoteUnavailable,
            },
            Self::Failed(failure) => MirrorResult::Failed { failure },
        }
    }
}

/// Why a mirror has no proof of its integrity.
#[derive(Debug, Clone, Copy)]
pub(super) enum IntegrityFailure {
    /// Git read the mirror and found damage.
    Broken,
    /// Git did not finish the check, so nothing is known about the mirror.
    Unknown(GitCallFailure),
}

impl IntegrityFailure {
    pub(super) const fn result(self, operation: MirrorOperation) -> MirrorResult {
        match self {
            Self::Broken => MirrorResult::IntegrityFailed,
            Self::Unknown(failure) => failure.result(operation),
        }
    }
}

impl MirrorLifecycle {
    /// Runs a clone or a fetch, first without a credential unless the target is known to need it.
    pub(super) async fn transfer(
        &self,
        request: &MirrorRequest,
        working_directory: &Path,
        operation: GitOperation,
        watched: (&Path, u64),
        cancellation: &mut Cancellation,
    ) -> Result<(), GitCallFailure> {
        let known = operation.subcommand() == Subcommand::Fetch;
        let mut authorized = operation.clone();
        if let Some(credentials) = request.credentials.clone() {
            authorized = authorized.with_credentials(credentials);
        }
        let first = if request.needs_credential {
            &authorized
        } else {
            &operation
        };
        let mut outcome = self
            .transfer_once(working_directory, first, watched, cancellation)
            .await?;
        let mut presented = request.needs_credential;
        if !presented && request.credentials.is_some() && asks_for_login(&outcome) {
            presented = true;
            outcome = self
                .transfer_once(working_directory, &authorized, watched, cancellation)
                .await?;
            if outcome.exit_code == 0 {
                self.database
                    .remember_credential(request.target_id)
                    .await
                    .map_err(|_| GitCallFailure::Failed(FailureClass::DependencyUnavailable))?;
            }
        }
        if outcome.exit_code == 0 {
            return Ok(());
        }
        if outcome.remote_failure() == RemoteFailure::RefsBlocked {
            return Err(GitCallFailure::RefsBlocked);
        }
        Err(GitCallFailure::Failed(transfer_class(
            outcome.remote_failure(),
            known && !presented,
        )))
    }

    /// Runs Git once and stops it when `watched` grows over its byte limit.
    async fn transfer_once(
        &self,
        working_directory: &Path,
        operation: &GitOperation,
        (directory, limit): (&Path, u64),
        cancellation: &mut Cancellation,
    ) -> Result<RunOutcome, GitCallFailure> {
        let runner = self.runner(working_directory.to_path_buf(), limit);
        let outcome = tokio::select! {
            outcome = run_git(&runner, operation, cancellation) => outcome?,
            () = grows_over(directory, limit) => return Err(GitCallFailure::OverBudget),
        };
        // A short transfer can end between two measurements.
        match directory_size(directory) {
            Ok(bytes) if bytes > limit => Err(GitCallFailure::OverBudget),
            _ => Ok(outcome),
        }
    }

    /// Writes the current address into the mirror. A renamed repository keeps its mirror.
    pub(super) async fn follow_rename(
        &self,
        mirror: &Path,
        source: &SourceUrl,
        cancellation: &mut Cancellation,
    ) -> Result<(), GitCallFailure> {
        let runner = self.runner(mirror.to_path_buf(), 0);
        let operation = GitOperation::set_origin(source);
        match run_git(&runner, &operation, cancellation).await?.exit_code {
            0 => Ok(()),
            _ => Err(GitCallFailure::Failed(FailureClass::DependencyUnavailable)),
        }
    }

    /// Checks every object and counts what the refs reach.
    pub(super) async fn integrity_evidence(
        &self,
        directory: &Path,
        cancellation: &mut Cancellation,
    ) -> Result<u64, IntegrityFailure> {
        let bytes = directory_size(directory).map_err(|_| {
            IntegrityFailure::Unknown(GitCallFailure::Failed(FailureClass::DependencyUnavailable))
        })?;
        let runner = self.runner(directory.to_path_buf(), bytes);
        let mut run = async |operation: GitOperation| {
            run_git(&runner, &operation, cancellation)
                .await
                .map_err(|failure| match failure {
                    GitCallFailure::Failed(FailureClass::MirrorCorruption) => {
                        IntegrityFailure::Broken
                    }
                    other => IntegrityFailure::Unknown(other),
                })
        };
        if run(GitOperation::fsck_full()).await?.exit_code != 0 {
            return Err(IntegrityFailure::Broken);
        }
        let refs = run(GitOperation::show_ref()).await?;
        if refs.stdout.is_empty() {
            // Git has nothing to preserve yet, and a bundle of nothing does not exist.
            return Err(IntegrityFailure::Unknown(GitCallFailure::Failed(
                FailureClass::UnsupportedSource,
            )));
        }
        let objects = run(GitOperation::count_all_objects()).await?;
        if refs.exit_code != 0 || objects.exit_code != 0 {
            return Err(IntegrityFailure::Broken);
        }
        std::str::from_utf8(&objects.stdout)
            .ok()
            .and_then(|count| count.trim().parse::<u64>().ok())
            .filter(|count| *count > 0)
            .ok_or(IntegrityFailure::Broken)
    }

    fn runner(&self, working_directory: PathBuf, bytes: u64) -> GitRunner {
        GitRunner::new(RunConfig {
            git_binary: self.settings.git_binary.clone(),
            allowed: vec![
                Subcommand::CloneMirror,
                Subcommand::Fetch,
                Subcommand::Fsck,
                Subcommand::ShowRef,
                Subcommand::RevList,
                Subcommand::Remote,
            ],
            working_directory,
            run_home: self.settings.work_root.join("runner-home"),
            deadline: time_limit_for(bytes),
            stdout_cap_bytes: REF_LIST_CAP_BYTES,
            stderr_cap_bytes: 1024 * 1024,
            credential_helper: self.settings.credential_helper.clone(),
        })
    }
}

async fn run_git(
    runner: &GitRunner,
    operation: &GitOperation,
    cancellation: &mut Cancellation,
) -> Result<RunOutcome, GitCallFailure> {
    if *cancellation.borrow_and_update() {
        return Err(GitCallFailure::Cancelled);
    }
    let cancelled = async {
        // A closed channel cancels nothing: its owner only stopped to watch.
        if cancellation.wait_for(|cancelled| *cancelled).await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        result = runner.run(operation) => result.map_err(|error| {
            GitCallFailure::Failed(match error {
                GitRunnerError::Timeout { .. } if operation.source().is_some() => {
                    FailureClass::RemoteUnavailable
                }
                GitRunnerError::IntegrityCheckFailed { .. } => FailureClass::MirrorCorruption,
                GitRunnerError::PathOutsideConfinement { .. } => FailureClass::UnsafePath,
                _ => FailureClass::DependencyUnavailable,
            })
        }),
        () = cancelled => Err(GitCallFailure::Cancelled),
    }
}

fn asks_for_login(outcome: &RunOutcome) -> bool {
    outcome.exit_code != 0 && outcome.remote_failure() == RemoteFailure::AuthenticationRequired
}

/// The class of a refused transfer. GitHub asks an anonymous caller to log in when a repository is
/// private and also when it does not exist. For a repository that Vault read without a login
/// before (`was_public`), that question means that the source is gone.
const fn transfer_class(failure: RemoteFailure, was_public: bool) -> FailureClass {
    match failure {
        RemoteFailure::AuthenticationRequired if !was_public => FailureClass::AuthRequired,
        RemoteFailure::AuthenticationRequired | RemoteFailure::NotFound => {
            FailureClass::RepositoryUnavailable
        }
        RemoteFailure::RateLimited => FailureClass::RateLimited,
        RemoteFailure::DiskFull => FailureClass::DiskFull,
        RemoteFailure::RefsBlocked | RemoteFailure::Unavailable => FailureClass::RemoteUnavailable,
    }
}

/// Ends when the directory holds more than `limit` bytes.
async fn grows_over(directory: &Path, limit: u64) {
    loop {
        tokio::time::sleep(MEASURE_EVERY).await;
        let watched = directory.to_path_buf();
        // A file can vanish between the listing and the measurement; the next round sees the rest.
        let size = tokio::task::spawn_blocking(move || directory_size(&watched)).await;
        if matches!(size, Ok(Ok(bytes)) if bytes > limit) {
            return;
        }
    }
}

pub(crate) fn directory_size(directory: &Path) -> Result<u64, std::io::Error> {
    let mut total = 0_u64;
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        if metadata.is_dir() {
            total = total.saturating_add(directory_size(&entry.path())?);
        } else if metadata.is_file() {
            total = total.saturating_add(metadata.len());
        } else {
            return Err(std::io::Error::other("mirror contains a non-regular entry"));
        }
    }
    Ok(total)
}

/// Removes what a killed Git leaves in a mirror: lock files and partial objects and packs. Both
/// block or waste, and neither holds data that a ref reaches.
///
/// A ref is a file with the name of the branch, so `tmp_` means something in `objects/` only. Git
/// refuses a ref whose name ends with `.lock`.
pub(super) fn remove_interrupted_files(mirror: &Path) -> Result<(), std::io::Error> {
    remove_leftovers(mirror, &|name| is_lock(name))?;
    remove_leftovers(&mirror.join("objects"), &|name| {
        is_lock(name) || name.to_string_lossy().starts_with("tmp_")
    })
}

fn is_lock(name: &OsStr) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|extension| extension == "lock")
}

fn remove_leftovers(
    directory: &Path,
    is_leftover: &dyn Fn(&OsStr) -> bool,
) -> Result<(), std::io::Error> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            remove_leftovers(&path, is_leftover)?;
        } else if is_leftover(&entry.file_name()) {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}
