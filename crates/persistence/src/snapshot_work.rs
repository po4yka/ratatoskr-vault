//! What the worker asks about stored snapshots: the latest one, what to check, what to drill.

use std::time::Duration;

use ratatoskr_vault_core::error::VaultError;
use ratatoskr_vault_core::snapshot::BlobRef;
use sqlx::Row as _;
use uuid::Uuid;

use crate::{Database, classify_status_update_failure};

/// The newest snapshot of a target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatestSnapshot {
    /// The snapshot.
    pub snapshot_id: Uuid,
    /// The canonical digest of its refs, in hex.
    pub ref_set_sha256: String,
    /// Whether it holds the Git LFS objects.
    pub includes_lfs: bool,
    /// The result of its last check, or nothing before the first one.
    pub check_passed: Option<bool>,
}

/// The evidence of a passed check, as a restore drill needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredCheck {
    /// The check.
    pub check_id: Uuid,
    /// The artifacts that it read, as a JSON list of blob references.
    pub checked_artifacts: serde_json::Value,
    /// The number of refs in the manifest.
    pub expected_ref_count: u64,
    /// The canonical digest of these refs, in hex.
    pub expected_ref_set_sha256: String,
}

/// The snapshot that a drill restores.
#[derive(Debug, Clone, PartialEq)]
pub struct DrillCandidate {
    /// The snapshot.
    pub snapshot_id: Uuid,
    /// The bytes of all its artifacts.
    pub total_bytes: u64,
    /// Whether it holds the Git LFS objects.
    pub includes_lfs: bool,
    /// Its last passed check.
    pub check: StoredCheck,
    /// The replica targets that hold every artifact, the one checked last first.
    pub replicas: Vec<Uuid>,
}

/// The rows that still stand for stored bytes.
pub(crate) const LIVE: &str = "status not in ('failed', 'quarantined', 'expired', 'deleted')";

impl Database {
    /// The mirror row of a target.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the query fails.
    pub async fn target_mirror(&self, target_id: Uuid) -> Result<Option<(Uuid, u64)>, VaultError> {
        let row: Option<(Uuid, i64)> = sqlx::query_as(
            "select mirror_id, bytes_on_disk from git_vault.mirrors where target_id = $1",
        )
        .bind(target_id)
        .fetch_optional(self.pool())
        .await
        .map_err(storage)?;
        Ok(row.map(|(mirror_id, bytes)| (mirror_id, u64::try_from(bytes).unwrap_or(0))))
    }

    /// Whether a target is the wiki of a repository, and whether the provider shows it only to an
    /// authorized caller.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the query fails.
    pub async fn target_access(&self, target_id: Uuid) -> Result<(bool, bool), VaultError> {
        sqlx::query_as(
            "select target_kind = 'wiki', needs_credential from git_vault.targets
             where target_id = $1",
        )
        .bind(target_id)
        .fetch_one(self.pool())
        .await
        .map_err(storage)
    }

    /// Remembers that the provider shows the repository only to an authorized caller.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the update fails.
    pub async fn remember_credential(&self, target_id: Uuid) -> Result<(), VaultError> {
        sqlx::query("update git_vault.targets set needs_credential = true where target_id = $1")
            .bind(target_id)
            .execute(self.pool())
            .await
            .map(|_| ())
            .map_err(storage)
    }

    /// The bytes of all other mirrors: as they are, and with the reservations of the runs that are
    /// on their way. The difference is free again when these runs end.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the query fails.
    pub async fn other_mirror_bytes(&self, target_id: Uuid) -> Result<(u64, u64), VaultError> {
        let (stored, committed): (i64, i64) = sqlx::query_as(
            "with reserved as (
                 select target_id, sum(reserved_bytes) as bytes
                 from git_vault.mirror_quota_reservations group by target_id
             )
             select coalesce(sum(mirrors.bytes_on_disk), 0)::bigint,
                    coalesce(sum(greatest(coalesce(reserved.bytes, 0),
                                          coalesce(mirrors.bytes_on_disk, 0))), 0)::bigint
             from git_vault.mirrors full join reserved using (target_id)
             where target_id <> $1",
        )
        .bind(target_id)
        .fetch_one(self.pool())
        .await
        .map_err(storage)?;
        Ok((
            u64::try_from(stored).unwrap_or(0),
            u64::try_from(committed).unwrap_or(0),
        ))
    }

    /// The failure class of the last failed copy of a target, in the words of the attempt.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the query fails.
    pub async fn last_copy_failure(&self, target_id: Uuid) -> Result<Option<String>, VaultError> {
        sqlx::query_scalar(
            "select attempts.failure_class from git_vault.replication_attempts attempts
             join git_vault.snapshot_artifacts using (artifact_id)
             join git_vault.snapshots using (snapshot_id)
             where snapshots.target_id = $1 and attempts.outcome = 'failed'
             order by attempts.finished_at desc, attempts.attempt_id desc limit 1",
        )
        .bind(target_id)
        .fetch_optional(self.pool())
        .await
        .map_err(storage)
    }

    /// The newest snapshot of a target that still stands for stored bytes.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the query fails.
    pub async fn latest_snapshot(
        &self,
        target_id: Uuid,
    ) -> Result<Option<LatestSnapshot>, VaultError> {
        let row: Option<(Uuid, String, bool, Option<bool>)> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "select snapshot_id, encode(refs_hash, 'hex'), includes_lfs,
                        (select outcome = 'passed' from git_vault.integrity_checks
                         where integrity_checks.snapshot_id = snapshots.snapshot_id
                         order by finished_at desc, check_id desc limit 1)
                 from git_vault.snapshots
                 where target_id = $1 and {LIVE}
                 order by created_at desc, snapshot_id desc limit 1"
            )))
            .bind(target_id)
            .fetch_optional(self.pool())
            .await
            .map_err(storage)?;
        Ok(row.map(
            |(snapshot_id, ref_set_sha256, includes_lfs, check_passed)| LatestSnapshot {
                snapshot_id,
                ref_set_sha256,
                includes_lfs,
                check_passed,
            },
        ))
    }

    /// The snapshots of a target whose last check failed, is missing or is older than `age`, the
    /// oldest check first.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the query fails.
    pub async fn snapshots_to_check(
        &self,
        target_id: Uuid,
        age: Duration,
        limit: u32,
    ) -> Result<Vec<Uuid>, VaultError> {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select snapshot_id from git_vault.snapshots
             left join lateral (
                 select outcome, finished_at from git_vault.integrity_checks
                 where integrity_checks.snapshot_id = snapshots.snapshot_id
                 order by finished_at desc, check_id desc limit 1
             ) as last on true
             where target_id = $1 and {LIVE}
               and (last.outcome is distinct from 'passed'
                    or last.finished_at <= now() - $2 * interval '1 second')
             order by last.finished_at nulls first, snapshot_id
             limit $3"
        )))
        .bind(target_id)
        .bind(seconds(age))
        .bind(i64::from(limit))
        .fetch_all(self.pool())
        .await
        .map_err(storage)
    }

    /// The time until the oldest check of a target is older than `age`.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the query fails.
    pub async fn next_check_in(
        &self,
        target_id: Uuid,
        age: Duration,
    ) -> Result<Duration, VaultError> {
        let left: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select coalesce(ceil(extract(epoch from
                        min(last.finished_at) + $2 * interval '1 second' - now())), $2)::bigint
             from git_vault.snapshots
             join lateral (
                 select max(finished_at) as finished_at from git_vault.integrity_checks
                 where integrity_checks.snapshot_id = snapshots.snapshot_id
             ) as last on true
             where target_id = $1 and {LIVE}"
        )))
        .bind(target_id)
        .bind(seconds(age))
        .fetch_one(self.pool())
        .await
        .map_err(storage)?;
        Ok(Duration::from_secs(u64::try_from(left).unwrap_or(0)))
    }

    /// The newest snapshot of a target whose last check passed, with the replicas that hold it.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the query fails or a stored value is out of range.
    pub async fn drill_candidate(
        &self,
        target_id: Uuid,
    ) -> Result<Option<DrillCandidate>, VaultError> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "select snapshots.snapshot_id, snapshots.includes_lfs, last.check_id, last.checked_artifacts,
                    last.expected_ref_count, encode(last.expected_refs_hash, 'hex') as refs,
                    (select coalesce(sum(size_bytes), 0)::bigint from git_vault.snapshot_artifacts
                     where snapshot_artifacts.snapshot_id = snapshots.snapshot_id) as bytes,
                    array(
                        select replica.replica_target_id from git_vault.replica_targets replica
                        join git_vault.replica_placements placement using (replica_target_id)
                        join git_vault.snapshot_artifacts artifact using (artifact_id)
                        where replica.enabled and artifact.snapshot_id = snapshots.snapshot_id
                        group by replica.replica_target_id
                        having count(*) = (
                            select count(*) from git_vault.snapshot_artifacts
                            where snapshot_artifacts.snapshot_id = snapshots.snapshot_id)
                        order by min(placement.last_verified_at) desc, replica.replica_target_id
                    ) as replicas
             from git_vault.snapshots
             join lateral (
                 select * from git_vault.integrity_checks
                 where integrity_checks.snapshot_id = snapshots.snapshot_id
                 order by finished_at desc, check_id desc limit 1
             ) as last on last.outcome = 'passed'
             where target_id = $1 and {LIVE}
             order by snapshots.created_at desc, snapshots.snapshot_id desc limit 1"
        )))
        .bind(target_id)
        .fetch_optional(self.pool())
        .await
        .map_err(storage)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let positive = |column: &str| -> Result<u64, VaultError> {
            let value: i64 = row.try_get(column).map_err(storage)?;
            u64::try_from(value).map_err(|_| VaultError::StorageFailed)
        };
        Ok(Some(DrillCandidate {
            snapshot_id: row.try_get("snapshot_id").map_err(storage)?,
            total_bytes: positive("bytes")?,
            includes_lfs: row.try_get("includes_lfs").map_err(storage)?,
            check: StoredCheck {
                check_id: row.try_get("check_id").map_err(storage)?,
                checked_artifacts: row.try_get("checked_artifacts").map_err(storage)?,
                expected_ref_count: positive("expected_ref_count")?,
                expected_ref_set_sha256: row.try_get("refs").map_err(storage)?,
            },
            replicas: row.try_get("replicas").map_err(storage)?,
        }))
    }

    /// The bytes that the mirrors of all targets take on this host.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the query fails.
    pub async fn stored_mirror_bytes(&self) -> Result<u64, VaultError> {
        let bytes: i64 = sqlx::query_scalar(
            "select coalesce(sum(bytes_on_disk), 0)::bigint from git_vault.mirrors",
        )
        .fetch_one(self.pool())
        .await
        .map_err(storage)?;
        u64::try_from(bytes).map_err(|_| VaultError::StorageFailed)
    }

    /// The bytes that the snapshots of all targets take on this host, each content once.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the query fails.
    pub async fn stored_snapshot_bytes(&self) -> Result<u64, VaultError> {
        let bytes: i64 = sqlx::query_scalar(
            "select coalesce(sum(size_bytes), 0)::bigint from (
                 select distinct sha256_hash, size_bytes from git_vault.snapshot_artifacts
                 join git_vault.snapshots using (snapshot_id)
                 where snapshots.status <> 'deleted' and not exists (
                     select 1 from git_vault.deletion_plans plan
                     where plan.snapshot_id = snapshots.snapshot_id
                       and plan.status = 'replica_deleting')
             ) as content",
        )
        .fetch_one(self.pool())
        .await
        .map_err(storage)?;
        u64::try_from(bytes).map_err(|_| VaultError::StorageFailed)
    }
}

/// Reads the blob references of a stored check.
impl StoredCheck {
    /// The artifacts that the check read.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the stored list is not one of blob references.
    pub fn artifacts(&self) -> Result<Vec<BlobRef>, VaultError> {
        serde_json::from_value(self.checked_artifacts.clone())
            .map_err(|_| VaultError::StorageFailed)
    }
}

fn seconds(duration: Duration) -> i64 {
    i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "map_err owns the database diagnostic before replacing it with the public taxonomy"
)]
fn storage(error: sqlx::Error) -> VaultError {
    classify_status_update_failure(&error)
}
