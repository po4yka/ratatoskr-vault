//! The tasks that prove a snapshot: the check of its bytes, its copies and its restore drill.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt as _;
use ratatoskr_vault_core::error::FailureClass;
use ratatoskr_vault_core::snapshot::{BlobRef, LfsEvidence, LfsObjectEvidence};
use ratatoskr_vault_gitrunner::time_limit_for;
use ratatoskr_vault_persistence::{ClaimedWork, DrillCandidate, WorkEnd, WorkTask};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::settings::Replica;
use super::{JobFailure, Worker};
use crate::replication::{
    ReplicationUnit, ReplicationUnitOutcome, ReplicationWorker, ReplicationWorkerSettings,
};
use crate::restore_verification::durable::{stored_drill, stored_verification};
use crate::restore_verification::{
    ReportOutcome, RestoreDrill, RestoreDrillSettings, VerificationFailure, VerificationReport,
};

/// How often a target without due copies is looked at again.
const LOOK_FOR_COPIES: Duration = Duration::from_hours(24);

impl Worker {
    /// Checks the snapshots of a target whose last check is missing, failed or too old.
    pub(super) async fn verify(&self, work: &ClaimedWork) -> Result<WorkEnd, JobFailure> {
        let settings = &self.settings.verification;
        let age = Duration::from_secs(settings.verification_frequency_seconds);
        let due = self
            .database
            .snapshots_to_check(work.target_id, age, settings.sample_size)
            .await?;
        let mut failed = None;
        for snapshot_id in &due {
            match self.check_snapshot(*snapshot_id).await {
                Err(JobFailure::Class(class)) => failed = failed.or(Some(class)),
                other => other?,
            }
        }
        if let Some(class) = failed {
            // The mirror can still build a good snapshot.
            self.database
                .bring_forward(work.target_id, WorkTask::Mirror)
                .await?;
            return Err(class.into());
        }
        Ok(WorkEnd::Succeeded {
            next: self.database.next_check_in(work.target_id, age).await?,
        })
    }

    /// Checks one snapshot and stores the evidence.
    pub(super) async fn check_snapshot(&self, snapshot_id: Uuid) -> Result<(), JobFailure> {
        let manifest = self.database.snapshot_manifest(snapshot_id).await?;
        let report = self.verifier.verify(snapshot_id, manifest);
        self.database
            .record_verification(&stored_verification(&report))
            .await?;
        report
            .failure
            .map_or(Ok(()), |failure| Err(check_class(failure).into()))
    }

    /// Copies what each replica target misses or what was not read back for a drill interval.
    pub(super) async fn copy(
        &self,
        work: &ClaimedWork,
        cancel: &CancellationToken,
    ) -> Result<WorkEnd, JobFailure> {
        let mut more = false;
        for replica in &self.replicas {
            more |= self.copy_to(work.target_id, replica, cancel).await?;
        }
        Ok(WorkEnd::Succeeded {
            next: if more {
                Duration::ZERO
            } else {
                LOOK_FOR_COPIES
            },
        })
    }

    /// Copies one admitted window and says whether more is due.
    async fn copy_to(
        &self,
        target_id: Uuid,
        replica: &Replica,
        cancel: &CancellationToken,
    ) -> Result<bool, JobFailure> {
        let config = &replica.config;
        let age = self.settings.verification.drill_frequency_seconds;
        let due = self
            .database
            .due_replication_units(
                replica.id,
                Some(target_id),
                unix_now().saturating_sub(age),
                config.max_backlog_items,
            )
            .await?;
        let mut admitted = Vec::new();
        let mut bytes = 0_u64;
        for unit in &due {
            bytes = bytes.saturating_add(unit.blob.size_bytes);
            if bytes > config.max_backlog_bytes {
                break;
            }
            admitted.push(ReplicationUnit {
                artifact_id: unit.artifact_id,
                replica_target_id: replica.id,
                blob: unit.blob.clone(),
            });
        }
        if admitted.is_empty() && !due.is_empty() {
            // One artifact alone is larger than the budget of this target.
            return Err(FailureClass::RepositoryTooLarge.into());
        }
        let transfers = usize::from(config.max_concurrent);
        let copier = ReplicationWorker::new(
            self.database.clone(),
            self.store.clone(),
            HashMap::from([(replica.id, replica.store.clone())]),
            ReplicationWorkerSettings {
                max_concurrent: transfers,
                // The request timeout covers the whole unit. After a crash nothing waits for this
                // lease: the recovery of the job ends the attempts of its target.
                lease: Duration::from_secs(config.request_timeout_seconds.saturating_add(60)),
            },
        );
        let more = admitted.len() < due.len()
            || u32::try_from(due.len()).is_ok_and(|items| items == config.max_backlog_items);
        let (halt, halted) = tokio::sync::watch::channel(false);
        let running = futures_util::stream::iter(admitted)
            .map(|unit| copier.run_unit_cancellable(unit, halted.clone()))
            .buffer_unordered(transfers)
            .collect::<Vec<_>>();
        tokio::pin!(running);
        let outcomes = tokio::select! {
            outcomes = &mut running => outcomes,
            () = cancel.cancelled() => {
                // Each transfer still aborts its multipart upload.
                halt.send_replace(true);
                running.await
            }
        };
        if outcomes
            .iter()
            .any(|outcome| *outcome != ReplicationUnitOutcome::Verified)
        {
            let class = self.database.last_copy_failure(target_id).await?;
            return Err(copy_class(class.as_deref()).into());
        }
        Ok(more)
    }

    /// Restores the newest checked snapshot into an empty directory, from a replica when one holds
    /// it, because that is the copy that counts after the loss of this host.
    pub(super) async fn drill(&self, work: &ClaimedWork) -> Result<WorkEnd, JobFailure> {
        let settings = &self.settings.verification;
        let frequency = Duration::from_secs(settings.drill_frequency_seconds);
        let Some(candidate) = self.database.drill_candidate(work.target_id).await? else {
            // No snapshot has a passed check. The check reports that, not the drill.
            return Ok(WorkEnd::Later {
                next: Duration::from_hours(1),
            });
        };
        let replica = candidate
            .replicas
            .iter()
            .find_map(|id| self.replicas.iter().find(|replica| replica.id == *id));
        // The restored repository is as large as the artifacts. A replica adds their download.
        let copies = if replica.is_some() { 2 } else { 1 };
        let needed = candidate.total_bytes.saturating_mul(copies);
        if needed > settings.scratch_byte_budget {
            return Err(FailureClass::RepositoryTooLarge.into());
        }
        let _share = self.scratch.take(needed, settings.scratch_byte_budget)?;
        let drill = RestoreDrill::new(
            RestoreDrillSettings {
                scratch_root: settings.scratch_root.clone(),
                live_mirror_root: self.settings.mirror.root.clone(),
                git_binary: self.settings.git.binary.clone(),
                deadline: Duration::from_secs(settings.per_drill_timeout_seconds)
                    .max(time_limit_for(candidate.total_bytes)),
            },
            self.store.clone(),
        )
        .map_err(|_| FailureClass::UnsafePath)?;
        let manifest = self
            .database
            .snapshot_manifest(candidate.snapshot_id)
            .await?;
        let checked = checked_report(&candidate, manifest)?;
        let report = match replica {
            Some(replica) => {
                drill
                    .run_from_replica(&checked, replica.id, &replica.store)
                    .await
            }
            None => drill.run(&checked).await,
        };
        self.database
            .record_restore_drill(&stored_drill(&report))
            .await?;
        match report.failure {
            None => Ok(WorkEnd::Succeeded { next: frequency }),
            Some(failure) => Err(drill_class(failure).into()),
        }
    }
}

/// The report of the stored check, as the drill reads it.
fn checked_report(
    candidate: &DrillCandidate,
    manifest: BlobRef,
) -> Result<VerificationReport, JobFailure> {
    let checked_artifacts = candidate.check.artifacts()?;
    let objects: Vec<_> = checked_artifacts
        .iter()
        .filter(|blob| blob.media_type == "application/octet-stream")
        .map(|blob| LfsObjectEvidence {
            oid: blob.sha256.clone(),
            blob: blob.clone(),
        })
        .collect();
    let lfs = candidate
        .includes_lfs
        .then(|| LfsEvidence::new(String::new(), objects));
    let now = SystemTime::now();
    Ok(VerificationReport {
        verification_id: candidate.check.check_id,
        snapshot_id: candidate.snapshot_id,
        manifest,
        started_at: now,
        finished_at: now,
        duration: Duration::ZERO,
        outcome: ReportOutcome::Passed,
        failure: None,
        stages: Vec::new(),
        checked_artifacts,
        expected_ref_count: usize::try_from(candidate.check.expected_ref_count)
            .map_err(|_| FailureClass::DependencyUnavailable)?,
        expected_ref_set_sha256: candidate.check.expected_ref_set_sha256.clone(),
        expected_lfs_object_count: lfs.as_ref().map(|lfs| lfs.objects.len()),
        expected_lfs_bytes: lfs.as_ref().map(|lfs| lfs.total_bytes),
        expected_lfs_aggregate_sha256: lfs.map(|lfs| lfs.aggregate_sha256),
    })
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

const fn check_class(failure: VerificationFailure) -> FailureClass {
    match failure {
        VerificationFailure::ManifestInvalid | VerificationFailure::RefMismatch => {
            FailureClass::ManifestMismatch
        }
        VerificationFailure::LfsInvalid => FailureClass::LfsIncomplete,
        VerificationFailure::IsolationFailed => FailureClass::UnsafePath,
        VerificationFailure::DiskFull => FailureClass::DiskFull,
        VerificationFailure::ReplicaUnavailable => FailureClass::RemoteUnavailable,
        VerificationFailure::TimedOut => FailureClass::DependencyUnavailable,
        VerificationFailure::HashMismatch | VerificationFailure::BundleInvalid => {
            FailureClass::ArtifactVerificationFailed
        }
    }
}

const fn drill_class(failure: VerificationFailure) -> FailureClass {
    match failure {
        VerificationFailure::HashMismatch
        | VerificationFailure::ManifestInvalid
        | VerificationFailure::BundleInvalid
        | VerificationFailure::RefMismatch => FailureClass::RestoreDrillFailed,
        other => check_class(other),
    }
}

/// The class of the word that a failed copy attempt stored.
fn copy_class(word: Option<&str>) -> FailureClass {
    match word {
        Some("local_unavailable" | "local_io" | "local_digest_mismatch") => {
            FailureClass::ArtifactVerificationFailed
        }
        Some("remote_checksum_mismatch" | "remote_truncated" | "remote_oversized") => {
            FailureClass::OffsiteMismatch
        }
        Some("size_limit") => FailureClass::RepositoryTooLarge,
        Some("invalid_input") => FailureClass::DependencyUnavailable,
        _ => FailureClass::RemoteUnavailable,
    }
}
