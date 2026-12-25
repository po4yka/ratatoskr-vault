//! Initial clone and periodic fetch of one confined bare mirror.
//!
//! This module is the only Vault service code that schedules Git. It admits a finite reservation
//! before starting a process, uses the typed runner for every command, publishes a clone only by
//! rename after checks, and appends terminal evidence for every path.

mod git;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ratatoskr_vault_core::error::{FailureClass, VaultError};
use ratatoskr_vault_core::mirror::{MirrorOperation, MirrorResult};
use ratatoskr_vault_core::target_state::TargetStatus;
use ratatoskr_vault_gitrunner::{ConfinedPath, Credentials, GitOperation, SourceUrl};
use ratatoskr_vault_persistence::{Database, LfsCollectionTerminal, QuotaReservationOutcome};
use tokio::sync::Semaphore;
use uuid::Uuid;

pub(crate) use self::git::directory_size;
use self::git::remove_interrupted_files;
use crate::lfs_collection::{LfsCollection, LfsCollectionError, LfsCollector};
use crate::run_dir::RunDir;

/// Trusted settings for the single-host mirror executor.
#[derive(Debug, Clone)]
pub struct MirrorLifecycleSettings {
    root: PathBuf,
    work_root: PathBuf,
    git_binary: PathBuf,
    credential_helper: PathBuf,
    per_mirror_max_bytes: u64,
    global_max_bytes: u64,
    admission_started: Option<tokio::sync::mpsc::UnboundedSender<Uuid>>,
    admission_release: Option<tokio::sync::watch::Receiver<bool>>,
}

impl MirrorLifecycleSettings {
    /// The settings of one executor, with budgets of zero that [`Self::with_budgets`] replaces.
    #[must_use]
    pub fn new(root: PathBuf, work_root: PathBuf, git_binary: PathBuf) -> Self {
        Self {
            root,
            work_root,
            git_binary,
            credential_helper: PathBuf::from("/usr/bin/false"),
            per_mirror_max_bytes: 0,
            global_max_bytes: 0,
            admission_started: None,
            admission_release: None,
        }
    }

    /// Test-only compact settings with finite budgets and the same four-worker cap as production.
    #[must_use]
    pub fn for_test(root: PathBuf, work_root: PathBuf, git_binary: PathBuf) -> Self {
        Self::new(root, work_root, git_binary).with_budgets(1_000_000, 4_000_000)
    }

    /// Names the service binary, which hands a credential to Git.
    #[must_use]
    pub fn with_credential_helper(mut self, helper: PathBuf) -> Self {
        self.credential_helper = helper;
        self
    }

    /// Replaces the finite byte budgets.
    #[must_use]
    pub fn with_budgets(mut self, per_mirror_max_bytes: u64, global_max_bytes: u64) -> Self {
        self.per_mirror_max_bytes = per_mirror_max_bytes;
        self.global_max_bytes = global_max_bytes;
        self
    }

    /// Reports and holds admitted test operations at one deterministic point, before Git starts.
    #[must_use]
    pub fn with_admission_test_hooks(
        mut self,
        started: tokio::sync::mpsc::UnboundedSender<Uuid>,
        release: tokio::sync::watch::Receiver<bool>,
    ) -> Self {
        self.admission_started = Some(started);
        self.admission_release = Some(release);
        self
    }
}

/// One source and its conservative growth reservation.
#[derive(Debug, Clone)]
pub struct MirrorRequest {
    target_id: Uuid,
    source: String,
    reservation_bytes: u64,
    lfs_enabled: bool,
    credentials: Option<Credentials>,
    needs_credential: bool,
    prune: bool,
}

impl MirrorRequest {
    /// Creates a request. The URL is validated before a Git process is constructed.
    #[must_use]
    pub fn new(target_id: Uuid, source: String, reservation_bytes: u64) -> Self {
        Self {
            target_id,
            source,
            reservation_bytes,
            lfs_enabled: false,
            credentials: None,
            needs_credential: false,
            prune: false,
        }
    }

    /// Adds the credential for a repository that the host does not show to everyone.
    ///
    /// Without `needed` Git first asks without it, and presents it only when the host asks for a
    /// login. The database then remembers that for the target.
    #[must_use]
    pub fn with_credentials(mut self, credentials: Option<Credentials>, needed: bool) -> Self {
        self.credentials = credentials;
        self.needs_credential = needed;
        self
    }

    /// Lets the fetch remove every ref that the source deleted.
    ///
    /// Only for a mirror whose present refs are in a checked snapshot.
    #[must_use]
    pub const fn pruning(mut self) -> Self {
        self.prune = true;
        self
    }

    /// Explicitly requires Git LFS collection inside this admitted lifecycle.
    #[must_use]
    pub const fn with_lfs(mut self) -> Self {
        self.lfs_enabled = true;
        self
    }
}

/// The returned terminal outcome, whose detailed evidence is durable in `PostgreSQL`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleOutcome {
    run_id: Uuid,
    mirror: MirrorResult,
    lfs_required: bool,
    lfs: Option<LfsCollection>,
    lfs_failure_class: Option<&'static str>,
    refs_blocked: bool,
    not_admitted: bool,
}

impl LifecycleOutcome {
    fn without_lfs(run_id: Uuid, mirror: MirrorResult, lfs_required: bool) -> Self {
        Self {
            run_id,
            mirror,
            lfs_required,
            lfs: None,
            lfs_failure_class: None,
            refs_blocked: false,
            not_admitted: false,
        }
    }

    /// Whether refs of the source are missing in the mirror, because refs that the source deleted
    /// block their names. A [pruning](MirrorRequest::pruning) run brings them.
    #[must_use]
    pub const fn has_blocked_refs(&self) -> bool {
        self.refs_blocked
    }

    const fn before_git(mut self) -> Self {
        self.not_admitted = true;
        self
    }

    /// Whether the budget refused the run before Git started.
    #[must_use]
    pub const fn is_not_admitted(&self) -> bool {
        self.not_admitted
    }

    /// The stored run that this outcome belongs to.
    #[must_use]
    pub const fn run_id(&self) -> Uuid {
        self.run_id
    }

    /// Why the run did not succeed, for the mirror or for the required LFS objects.
    #[must_use]
    pub fn failure_class(&self) -> Option<FailureClass> {
        self.mirror
            .failure_class()
            .or_else(|| self.lfs_failure_class.and_then(FailureClass::from_code))
    }

    /// Whether this run published or refreshed a verified mirror.
    #[must_use]
    pub const fn is_success(&self) -> bool {
        self.mirror.is_success() && (!self.lfs_required || self.lfs.is_some())
    }

    /// The closed result; detailed diagnostics stay bounded in the durable run evidence.
    #[must_use]
    pub const fn result(&self) -> MirrorResult {
        self.mirror
    }

    /// Complete LFS evidence only when explicitly required and successfully collected.
    #[must_use]
    pub const fn lfs(&self) -> Option<&LfsCollection> {
        self.lfs.as_ref()
    }

    /// Stable typed failure class when required LFS collection did not complete.
    #[must_use]
    pub const fn lfs_failure_class(&self) -> Option<&'static str> {
        self.lfs_failure_class
    }
}

/// Shared lifecycle executor. One semaphore serves clone and fetch alike.
#[derive(Debug, Clone)]
pub struct MirrorLifecycle {
    database: Database,
    settings: MirrorLifecycleSettings,
    permits: Arc<Semaphore>,
    lfs_collector: Option<LfsCollector>,
}

impl MirrorLifecycle {
    /// Builds a lifecycle executor after preparing only its two configured, owned roots.
    ///
    /// # Errors
    ///
    /// Returns [`VaultError::StorageFailed`] when the configured roots cannot be created or when
    /// a zero budget would make all work impossible.
    pub fn new(database: Database, settings: MirrorLifecycleSettings) -> Result<Self, VaultError> {
        if settings.per_mirror_max_bytes == 0 || settings.global_max_bytes == 0 {
            return Err(VaultError::StorageFailed);
        }
        std::fs::create_dir_all(&settings.root).map_err(storage_failure)?;
        std::fs::create_dir_all(&settings.work_root).map_err(storage_failure)?;
        Ok(Self {
            database,
            settings,
            permits: Arc::new(Semaphore::new(4)),
            lfs_collector: None,
        })
    }

    /// Attaches the explicitly configured LFS collector used only by LFS-enabled requests.
    #[must_use]
    pub fn with_lfs_collector(mut self, collector: LfsCollector) -> Self {
        self.lfs_collector = Some(collector);
        self
    }

    /// Runs an admitted initial clone or periodic fetch to one terminal durable result.
    ///
    /// # Errors
    ///
    /// Returns [`VaultError::InvalidDelivery`] for a disallowed source URL and
    /// [`VaultError::StorageFailed`] when admission or terminal evidence cannot be persisted.
    pub async fn run(&self, request: MirrorRequest) -> Result<LifecycleOutcome, VaultError> {
        let (_sender, mut cancellation) = tokio::sync::watch::channel(false);
        self.run_cancellable(request, &mut cancellation).await
    }

    /// Runs a lifecycle request while observing cooperative cancellation.
    ///
    /// The check happens after durable admission and before any Git process starts, which gives a
    /// scheduler a deterministic stop point. Once Git is running its runner process group is
    /// cancellation-safe on future drop; later scheduling integration can signal this receiver
    /// while the runner future is selected.
    ///
    /// # Errors
    ///
    /// Returns [`VaultError::InvalidDelivery`] for a disallowed source URL and
    /// [`VaultError::StorageFailed`] for database, path, or cancellation-channel failures.
    pub async fn run_cancellable(
        &self,
        request: MirrorRequest,
        cancellation: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<LifecycleOutcome, VaultError> {
        let _permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| VaultError::StorageFailed)?;
        let source =
            SourceUrl::parse(&request.source).map_err(|_| VaultError::InvalidDelivery {
                field: "source_url",
            })?;
        let published = self.mirror_path(request.target_id)?;
        let operation = if published.exists() {
            MirrorOperation::Fetch
        } else {
            MirrorOperation::InitialClone
        };
        self.transition_started(request.target_id, operation)
            .await?;

        let run_id = Uuid::now_v7();
        let reservation_bytes = self.admitted_reservation(&request);
        let admission = self
            .database
            .reserve_mirror_quota(
                request.target_id,
                run_id,
                reservation_bytes,
                self.settings.per_mirror_max_bytes,
                self.settings.global_max_bytes,
            )
            .await?;
        if admission == QuotaReservationOutcome::QuotaExceeded {
            let result = MirrorResult::QuotaRefused;
            self.finish(request.target_id, run_id, operation, result)
                .await?;
            let refused = LifecycleOutcome::without_lfs(run_id, result, request.lfs_enabled);
            return Ok(refused.before_git());
        }

        if let Some(started) = &self.settings.admission_started {
            let _ignored = started.send(request.target_id);
        }
        if let Some(release) = self.settings.admission_release.as_ref() {
            let mut release = release.clone();
            while !*release.borrow_and_update() {
                if release.changed().await.is_err() {
                    return Err(VaultError::StorageFailed);
                }
            }
        }

        if *cancellation.borrow_and_update() {
            let result = MirrorResult::Interrupted {
                checkpoint: operation.checkpoint(),
            };
            self.finish(request.target_id, run_id, operation, result)
                .await?;
            let lfs_required = request.lfs_enabled;
            return Ok(LifecycleOutcome::without_lfs(run_id, result, lfs_required));
        }

        let mut refs_blocked = false;
        let result = match operation {
            MirrorOperation::InitialClone => {
                self.clone_and_verify(&request, run_id, &source, cancellation)
                    .await
            }
            MirrorOperation::Fetch => {
                self.fetch_and_verify(
                    &request,
                    &source,
                    &published,
                    cancellation,
                    &mut refs_blocked,
                )
                .await
            }
        };
        let lfs_result = self.collect_lfs(&request, result).await;
        self.finish(request.target_id, run_id, operation, result)
            .await?;
        let (lfs, lfs_failure_class) = self
            .persist_lfs_result(request.target_id, run_id, lfs_result)
            .await?;
        if request.lfs_enabled && lfs.is_none() && result.is_success() {
            self.database
                .set_target_status(
                    request.target_id,
                    TargetStatus::Degraded,
                    lfs_failure_class.and_then(FailureClass::from_code),
                )
                .await?;
        }
        Ok(LifecycleOutcome {
            run_id,
            mirror: result,
            lfs_required: request.lfs_enabled,
            lfs,
            lfs_failure_class,
            refs_blocked,
            not_admitted: false,
        })
    }

    fn admitted_reservation(&self, request: &MirrorRequest) -> u64 {
        let lfs = request.lfs_enabled.then(|| {
            self.lfs_collector
                .as_ref()
                .map_or(0, LfsCollector::reservation_bytes)
        });
        request.reservation_bytes.saturating_add(lfs.unwrap_or(0))
    }

    async fn collect_lfs(
        &self,
        request: &MirrorRequest,
        result: MirrorResult,
    ) -> Option<Result<LfsCollection, LfsCollectionError>> {
        if !result.is_success() || !request.lfs_enabled {
            return None;
        }
        match &self.lfs_collector {
            Some(collector) => Some(
                collector
                    .collect(Path::new(&mirror_relative_path(request.target_id)))
                    .await,
            ),
            None => Some(Err(LfsCollectionError::ToolUnavailable)),
        }
    }

    async fn persist_lfs_result(
        &self,
        target_id: Uuid,
        run_id: Uuid,
        result: Option<Result<LfsCollection, LfsCollectionError>>,
    ) -> Result<(Option<LfsCollection>, Option<&'static str>), VaultError> {
        match result {
            Some(Ok(collection)) => {
                self.database
                    .record_lfs_collection(
                        target_id,
                        run_id,
                        LfsCollectionTerminal::Complete(&collection.evidence),
                    )
                    .await?;
                Ok((Some(collection), None))
            }
            Some(Err(error)) => {
                let failure_class = lfs_failure_class(&error);
                self.database
                    .record_lfs_collection(
                        target_id,
                        run_id,
                        LfsCollectionTerminal::Failed { failure_class },
                    )
                    .await?;
                Ok((None, Some(failure_class)))
            }
            None => Ok((None, None)),
        }
    }

    /// The identifier-derived published location. Repository names never influence it.
    ///
    /// # Errors
    ///
    /// Returns [`VaultError::StorageFailed`] when the configured root cannot confine the path.
    pub fn mirror_path(&self, target_id: Uuid) -> Result<PathBuf, VaultError> {
        let relative = mirror_relative_path(target_id);
        ConfinedPath::new(&self.settings.root, Path::new(&relative))
            .map(|path| path.as_path().to_path_buf())
            .map_err(|_| VaultError::StorageFailed)
    }

    async fn transition_started(
        &self,
        target_id: Uuid,
        operation: MirrorOperation,
    ) -> Result<(), VaultError> {
        let status = match operation {
            MirrorOperation::InitialClone => TargetStatus::Cloning,
            MirrorOperation::Fetch => TargetStatus::Fetching,
        };
        let database = &self.database;
        let before = database.observed_status(target_id).await?;
        let unseen = matches!(
            before,
            Some(TargetStatus::Requested | TargetStatus::Degraded | TargetStatus::Cloning)
        );
        if operation == MirrorOperation::InitialClone && !unseen {
            // The mirror was there and its directory is not. That is a loss, not a first clone.
            let reason = Some(FailureClass::MirrorCorruption);
            database
                .set_target_status(target_id, TargetStatus::Degraded, reason)
                .await?;
        }
        database.set_target_status(target_id, status, None).await
    }

    async fn clone_and_verify(
        &self,
        request: &MirrorRequest,
        run_id: Uuid,
        source: &SourceUrl,
        cancellation: &mut tokio::sync::watch::Receiver<bool>,
    ) -> MirrorResult {
        let run_relative = format!("runs/{run_id}");
        let run_root = self.settings.work_root.join(&run_relative);
        let stage_relative = format!("{run_relative}/mirror.git");
        if std::fs::create_dir_all(&run_root).is_err() {
            return MirrorResult::Failed {
                failure: FailureClass::DependencyUnavailable,
            };
        }
        let _cleanup = RunDir(run_root);
        let Ok(stage) = ConfinedPath::new(&self.settings.work_root, Path::new(&stage_relative))
        else {
            return MirrorResult::Failed {
                failure: FailureClass::UnsafePath,
            };
        };
        let limit = self.admitted_reservation(request);
        let operation = GitOperation::clone_mirror(source, &stage);
        if let Err(failure) = self
            .transfer(
                request,
                &self.settings.work_root,
                operation,
                (stage.as_path(), limit),
                cancellation,
            )
            .await
        {
            return failure.result(MirrorOperation::InitialClone);
        }
        let evidence = self.integrity_evidence(stage.as_path(), cancellation).await;
        match evidence {
            Ok(object_count) => match self.publish_staging(request.target_id, stage.as_path()) {
                Ok(bytes_on_disk) => MirrorResult::Succeeded {
                    object_count,
                    bytes_on_disk,
                },
                Err(_) => MirrorResult::Failed {
                    failure: FailureClass::DependencyUnavailable,
                },
            },
            Err(failure) => failure.result(MirrorOperation::InitialClone),
        }
    }

    async fn fetch_and_verify(
        &self,
        request: &MirrorRequest,
        source: &SourceUrl,
        published: &Path,
        cancellation: &mut tokio::sync::watch::Receiver<bool>,
        refs_blocked: &mut bool,
    ) -> MirrorResult {
        // The lease of the worker makes this run the only writer, so a lock or a partial pack here
        // belongs to a process that died.
        if remove_interrupted_files(published).is_err() {
            return MirrorResult::Failed {
                failure: FailureClass::DependencyUnavailable,
            };
        }
        if let Err(failure) = self.follow_rename(published, source, cancellation).await {
            return failure.result(MirrorOperation::Fetch);
        }
        let limit = self.admitted_reservation(request);
        let operation = if request.prune {
            GitOperation::fetch_all_and_prune(source)
        } else {
            GitOperation::fetch_all(source)
        };
        let watched = (published, limit);
        match self
            .transfer(request, published, operation, watched, cancellation)
            .await
        {
            Ok(()) => {}
            // Git updated every other ref. The caller preserves the mirror as it is, then prunes.
            Err(git::GitCallFailure::RefsBlocked) if !request.prune => *refs_blocked = true,
            Err(failure) => {
                let _ignored = remove_interrupted_files(published);
                return failure.result(MirrorOperation::Fetch);
            }
        }
        match self.integrity_evidence(published, cancellation).await {
            Ok(object_count) => match directory_size(published) {
                Ok(bytes_on_disk) => MirrorResult::Succeeded {
                    object_count,
                    bytes_on_disk,
                },
                Err(_) => MirrorResult::Failed {
                    failure: FailureClass::DependencyUnavailable,
                },
            },
            Err(failure) => failure.result(MirrorOperation::Fetch),
        }
    }

    fn publish_staging(&self, target_id: Uuid, staging: &Path) -> Result<u64, std::io::Error> {
        let published = self
            .mirror_path(target_id)
            .map_err(|_| std::io::Error::other("path"))?;
        let parent = published
            .parent()
            .ok_or_else(|| std::io::Error::other("parent"))?;
        std::fs::create_dir_all(parent)?;
        std::fs::rename(staging, &published)?;
        directory_size(&published)
    }

    async fn finish(
        &self,
        target_id: Uuid,
        run_id: Uuid,
        operation: MirrorOperation,
        result: MirrorResult,
    ) -> Result<(), VaultError> {
        self.database
            .record_mirror_run(target_id, run_id, operation, result)
            .await?;
        match result {
            MirrorResult::Succeeded { bytes_on_disk, .. } => {
                self.database
                    .ensure_mirror(target_id, &mirror_relative_path(target_id))
                    .await?;
                self.database
                    .record_verified_mirror(target_id, bytes_on_disk)
                    .await?;
                self.database
                    .set_target_status(target_id, TargetStatus::Ready, None)
                    .await
            }
            MirrorResult::IntegrityFailed => {
                self.database.mark_mirror_degraded(target_id).await?;
                self.degrade(target_id, result).await
            }
            _ => self.degrade(target_id, result).await,
        }
    }

    async fn degrade(&self, target_id: Uuid, result: MirrorResult) -> Result<(), VaultError> {
        self.database
            .set_target_status(target_id, TargetStatus::Degraded, result.failure_class())
            .await
    }
}

fn lfs_failure_class(error: &LfsCollectionError) -> &'static str {
    match error {
        LfsCollectionError::QuotaExceeded => FailureClass::QuotaExceeded.code(),
        LfsCollectionError::UnsafePath => FailureClass::UnsafePath.code(),
        LfsCollectionError::Runner(ratatoskr_vault_gitrunner::LfsRunnerError::Interrupted) => {
            FailureClass::Interrupted.code()
        }
        LfsCollectionError::Runner(
            ratatoskr_vault_gitrunner::LfsRunnerError::SpawnFailed { .. }
            | ratatoskr_vault_gitrunner::LfsRunnerError::InvalidConfiguration { .. },
        )
        | LfsCollectionError::Storage => FailureClass::DependencyUnavailable.code(),
        // Nothing changes until a person configures the collector.
        LfsCollectionError::ToolUnavailable => FailureClass::CollectorUnsupported.code(),
        LfsCollectionError::Runner(ratatoskr_vault_gitrunner::LfsRunnerError::Timeout {
            ..
        }) => FailureClass::RemoteUnavailable.code(),
        LfsCollectionError::Runner(
            ratatoskr_vault_gitrunner::LfsRunnerError::OutputLimitExceeded { .. },
        )
        | LfsCollectionError::ToolFailed { .. }
        | LfsCollectionError::InvalidEnumeration
        | LfsCollectionError::MissingOrCorrupt => FailureClass::LfsIncomplete.code(),
    }
}

fn mirror_relative_path(target_id: Uuid) -> String {
    let hex = target_id.as_simple().to_string();
    let mut shard = String::with_capacity(2);
    shard.extend(hex.chars().take(2));
    format!("mirrors/{shard}/{}.git", target_id.as_hyphenated())
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "map_err passes ownership directly and the error is emitted only on the diagnostic channel"
)]
fn storage_failure(error: std::io::Error) -> VaultError {
    tracing::warn!(%error, "mirror lifecycle filesystem operation failed");
    VaultError::StorageFailed
}
