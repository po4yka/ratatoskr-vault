//! What the worker is built from: the configuration sections that it needs, and the parts.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ratatoskr_service_runtime::BoxError;
use ratatoskr_vault_blobstore::LocalBlobStore;
use ratatoskr_vault_blobstore::replica::ReplicaStore;
use ratatoskr_vault_core::config::{
    GitConfig, LfsConfig, MirrorLifecycleConfig, ReplicaTargetConfig, SnapshotsConfig, VaultConfig,
    VerificationConfig,
};
use ratatoskr_vault_core::retention::RetentionPolicy;
use ratatoskr_vault_gitrunner::{
    GitRunner, LfsTransferMode, RunConfig, Subcommand, time_limit_for,
};
use ratatoskr_vault_persistence::{Database, ReplicaTargetObservation};
use tokio::sync::Semaphore;
use tokio::time::Instant;
use uuid::Uuid;

use super::{Budget, Worker};
use crate::lfs_collection::{LfsCollectionSettings, LfsCollector};
use crate::mirror_lifecycle::{MirrorLifecycle, MirrorLifecycleSettings};
use crate::restore_verification::ArtifactVerifier;
use crate::snapshot_lifecycle::{SnapshotLifecycle, SnapshotSettings};
use crate::wiki::WikiCoordinator;

/// The longest chain of manifests that a check follows. An hourly snapshot reaches it after more
/// than 11 years.
const MAX_MANIFEST_CHAIN: usize = 100_000;

/// Everything that the worker reads from the configuration.
#[derive(Debug, Clone)]
pub struct WorkerSettings {
    pub(super) mirror: MirrorLifecycleConfig,
    pub(super) git: GitConfig,
    /// The binary of this service, which Git starts to ask for the token.
    pub(super) service_binary: PathBuf,
    pub(super) snapshots: SnapshotsConfig,
    pub(super) retention: RetentionPolicy,
    pub(super) lfs: Option<LfsConfig>,
    pub(super) verification: VerificationConfig,
    pub(super) replicas: Vec<(String, ReplicaTargetConfig)>,
    pub(super) provider: String,
    pub(super) max_jobs: usize,
    pub(super) poll: Duration,
    pub(super) lease: Duration,
}

/// One enabled replica target.
#[derive(Debug, Clone)]
pub(super) struct Replica {
    pub(super) id: Uuid,
    pub(super) config: ReplicaTargetConfig,
    pub(super) store: ReplicaStore,
}

impl WorkerSettings {
    /// The settings of a complete configuration, or nothing when the mirror, the snapshot or the
    /// verification section is missing: a mirror without a checked snapshot is no backup.
    ///
    /// `service_binary` is the path of this program, read once at the start: later the file can be
    /// replaced, and Linux then calls the running program `<path> (deleted)`.
    #[must_use]
    pub fn from_config(config: &VaultConfig, service_binary: PathBuf) -> Option<Self> {
        let mirror = config.mirror.clone()?;
        Some(Self {
            max_jobs: usize::from(mirror.max_concurrent_operations),
            mirror,
            git: config.git.clone(),
            service_binary,
            snapshots: config.snapshots.clone()?,
            retention: config.retention.policy(),
            lfs: config.lfs.clone(),
            verification: config.verification.clone()?,
            replicas: config
                .replicas
                .iter()
                .flat_map(|replicas| &replicas.targets)
                .filter(|(_name, target)| target.enabled)
                .map(|(name, target)| (name.clone(), target.clone()))
                .collect(),
            provider: "https://github.com".to_owned(),
            poll: Duration::from_secs(5),
            lease: Duration::from_mins(2),
        })
    }

    /// Replaces the address of the provider and the two intervals, for a test with local
    /// repositories.
    #[must_use]
    pub fn for_test(mut self, provider: String, poll: Duration, lease: Duration) -> Self {
        self.provider = provider;
        self.poll = poll;
        self.lease = lease;
        self
    }
}

impl Worker {
    pub(super) async fn build(
        database: Database,
        settings: WorkerSettings,
    ) -> Result<Self, BoxError> {
        let store = LocalBlobStore::new(
            settings.snapshots.root.clone(),
            settings.snapshots.max_bundle_bytes,
        )?;
        let mirror = &settings.mirror;
        let mut lifecycle = MirrorLifecycle::new(
            database.clone(),
            MirrorLifecycleSettings::new(
                mirror.root.clone(),
                mirror.work_root.clone(),
                settings.git.binary.clone(),
            )
            .with_credential_helper(settings.service_binary.clone())
            .with_budgets(mirror.per_mirror_max_bytes, mirror.global_max_bytes),
        )
        .map_err(|error| format!("the mirror roots are not usable: {error:?}"))?;
        // Only the configuration is read here. Vault starts without the `git-lfs` binary, and only
        // a target whose policy asks for LFS fails without it.
        if let Some(lfs) = &settings.lfs {
            lifecycle = lifecycle.with_lfs_collector(LfsCollector::new(
                LfsCollectionSettings {
                    lfs_binary: lfs.binary.clone(),
                    mirror_root: mirror.root.clone(),
                    work_root: mirror.work_root.clone(),
                    stage_max_bytes: lfs.stage_max_bytes,
                    max_objects: usize::try_from(lfs.max_objects)?,
                    deadline: Duration::from_secs(lfs.operation_timeout_seconds),
                    transfer_mode: if settings.provider.starts_with("file://") {
                        LfsTransferMode::StandaloneFile
                    } else {
                        LfsTransferMode::Basic
                    },
                },
                store.clone(),
            )?);
        }
        let snapshots = SnapshotLifecycle::new(
            database.clone(),
            SnapshotSettings {
                work_root: mirror.work_root.clone(),
                git_binary: settings.git.binary.clone(),
                max_bytes: settings.snapshots.max_bundle_bytes,
                manifest_signer: Arc::new(settings.verification.manifest_signing_key()?),
            },
            store.clone(),
        )?;
        let verifier = ArtifactVerifier::new(
            store.clone(),
            settings.verification.trusted_manifest_keys()?,
            MAX_MANIFEST_CHAIN,
        );
        let wiki =
            WikiCoordinator::new(database.clone(), probe_runner(&settings), lifecycle.clone());
        let replicas = register_replicas(&database, &settings.replicas).await?;
        database
            .retry_after_restart()
            .await
            .map_err(|error| format!("the stored work is not usable: {error:?}"))?;
        Ok(Self {
            copies: Arc::new(Semaphore::new(1)),
            drills: Arc::new(Semaphore::new(usize::from(
                settings.verification.max_concurrent,
            ))),
            scratch: Budget::default(),
            new_snapshots: Budget::default(),
            snapshot_disk: Budget::default(),
            quiet_until: Mutex::new(Instant::now()),
            database,
            store,
            lifecycle,
            snapshots,
            verifier,
            wiki,
            replicas,
            settings,
        })
    }

    /// Removes the directories and the temporary files of runs that died with their process. The
    /// caller made sure that no other process works.
    pub(super) async fn remove_leftovers(&self) {
        let work = &self.settings.mirror.work_root;
        let directories = [
            work.join("runs"),
            work.join("snapshot-runs"),
            // A killed Git run leaves its credential file here.
            work.join("runner-home"),
            self.settings.verification.scratch_root.join("runs"),
        ];
        let store = self.store.clone();
        let removed = tokio::task::spawn_blocking(move || {
            for directory in directories {
                match std::fs::remove_dir_all(&directory) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        return Err(error.to_string());
                    }
                    _ => {}
                }
            }
            store.remove_unfinished().map_err(|error| error.to_string())
        })
        .await;
        if !matches!(removed, Ok(Ok(()))) {
            tracing::warn!(?removed, "files of earlier runs could not be removed");
        }
    }
}

/// Stores which replica targets exist now, and opens a client for each.
async fn register_replicas(
    database: &Database,
    configured: &[(String, ReplicaTargetConfig)],
) -> Result<Vec<Replica>, BoxError> {
    let names: Vec<String> = configured
        .iter()
        .map(|(name, _config)| name.clone())
        .collect();
    database
        .retire_replica_targets(&names)
        .await
        .map_err(|error| format!("the replica targets could not be stored: {error:?}"))?;
    let mut replicas = Vec::with_capacity(configured.len());
    for (name, config) in configured {
        let id = database
            .observe_replica_target(&ReplicaTargetObservation {
                replica_target_id: Uuid::now_v7(),
                name: name.clone(),
                endpoint_origin: config.endpoint.origin().ascii_serialization(),
                bucket: config.bucket.clone(),
                key_prefix: config.key_prefix.clone(),
                required: config.required,
                enabled: true,
            })
            .await
            .map_err(|error| format!("the replica target {name} is not usable: {error:?}"))?;
        replicas.push(Replica {
            id,
            config: config.clone(),
            store: ReplicaStore::new(name.clone(), config.clone())?,
        });
    }
    Ok(replicas)
}

fn probe_runner(settings: &WorkerSettings) -> GitRunner {
    let work_root = &settings.mirror.work_root;
    GitRunner::new(RunConfig {
        git_binary: settings.git.binary.clone(),
        allowed: vec![Subcommand::LsRemote],
        working_directory: PathBuf::from(work_root),
        run_home: work_root.join("runner-home"),
        deadline: time_limit_for(0),
        stdout_cap_bytes: ratatoskr_vault_gitrunner::REF_LIST_CAP_BYTES,
        stderr_cap_bytes: 64 * 1024,
        credential_helper: settings.service_binary.clone(),
    })
}
