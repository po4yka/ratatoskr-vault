//! What a user can read: the own mirrors and the restore drills of them.
//!
//! Every query starts from `target_users`, so a target of nobody or of another user is not there.
//! A wiki belongs to the users of its repository.

use std::collections::BTreeMap;

use ratatoskr_identifiers::WireTimestamp;
use ratatoskr_vault_core::error::VaultError;
use ratatoskr_vault_core::target_state::TargetStatus;
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use sqlx::types::Json;
use uuid::Uuid;

use crate::snapshot_work::LIVE;
use crate::{Database, classify_status_update_failure};

/// The place of a row in its list. Neither part ever changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageKey {
    /// Microseconds since 1970, which is the precision of the database.
    pub at_micros: i64,
    /// The identifier of the row.
    pub id: Uuid,
}

/// One page of a list.
#[derive(Debug, Clone)]
pub struct Page<T> {
    /// The rows, newest first.
    pub items: Vec<T>,
    /// The last row, when more rows follow.
    pub next: Option<PageKey>,
}

/// One repository or wiki that Vault keeps for the user.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mirror {
    /// The identity of the mirror.
    pub mirror_id: Uuid,
    /// `repository` or `wiki`.
    pub kind: String,
    /// For a wiki: the mirror of its repository.
    pub parent_mirror_id: Option<Uuid>,
    /// The id of the repository in the GitHub catalog. A wiki has the id of its repository.
    pub repository_id: Option<Uuid>,
    /// `owner/name`, when the policy named it.
    pub full_name: Option<String>,
    /// The state of the target.
    pub state: String,
    /// Why the state is `degraded`.
    pub failure_code: Option<String>,
    /// What the user wants to be kept.
    pub policy: DesiredPolicy,
    /// When Vault first heard of the repository.
    #[serde(deserialize_with = "instant")]
    pub added_at: WireTimestamp,
    /// The space of the mirror on the host, without its snapshots.
    pub size_bytes: Option<u64>,
    /// The last successful fetch.
    #[serde(deserialize_with = "optional_instant")]
    pub last_fetch_at: Option<WireTimestamp>,
    /// The newest kept snapshot, checked or not.
    pub last_snapshot: Option<LastSnapshot>,
    /// The newest check of a snapshot, passed or failed.
    pub last_check: Option<LastCheck>,
    /// The newest kept snapshot whose last check passed.
    pub last_verified_snapshot: Option<VerifiedSnapshot>,
    /// The newest kept snapshot that is complete in the S3 storage.
    pub last_copy: Option<OffHostCopy>,
    /// The newest restore drill, passed or failed.
    pub last_drill: Option<LastDrill>,
}

/// The policy that governs a mirror.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "four independent flags of the policy contract"
)]
pub struct DesiredPolicy {
    /// The preservation level of the policy contract.
    pub level: String,
    /// How often the mirror is fetched.
    pub cadence: String,
    /// Whether the user pinned the repository.
    pub pinned: bool,
    /// Whether the wiki is wanted.
    pub include_wiki: bool,
    /// Whether the releases are wanted.
    pub include_releases: bool,
    /// Whether the issues are wanted.
    pub include_issues: bool,
}

/// The newest snapshot of a mirror.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastSnapshot {
    /// The snapshot.
    pub snapshot_id: Uuid,
    /// When it was built.
    #[serde(deserialize_with = "instant")]
    pub created_at: WireTimestamp,
    /// All its bytes, with the LFS objects and without the manifest.
    pub size_bytes: u64,
    /// Whether it has LFS objects.
    pub includes_lfs: bool,
}

/// The newest check of the stored bytes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastCheck {
    /// The snapshot that was checked.
    pub snapshot_id: Uuid,
    /// `passed` or `failed`.
    pub outcome: String,
    /// Why it failed.
    pub failure_code: Option<String>,
    /// When it ended.
    #[serde(deserialize_with = "instant")]
    pub finished_at: WireTimestamp,
}

/// A snapshot that passed its last check.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifiedSnapshot {
    /// The snapshot.
    pub snapshot_id: Uuid,
    /// When it was built.
    #[serde(deserialize_with = "instant")]
    pub created_at: WireTimestamp,
    /// When its last check passed.
    #[serde(deserialize_with = "instant")]
    pub verified_at: WireTimestamp,
    /// All its bytes, with the LFS objects and without the manifest.
    pub size_bytes: u64,
    /// Whether it has LFS objects.
    pub includes_lfs: bool,
}

/// A snapshot that is complete at one S3 storage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OffHostCopy {
    /// The snapshot.
    pub snapshot_id: Uuid,
    /// When its last object was there.
    #[serde(deserialize_with = "instant")]
    pub copied_at: WireTimestamp,
    /// Since when every object of it was read back and compared.
    #[serde(deserialize_with = "instant")]
    pub verified_at: WireTimestamp,
}

/// The newest restore drill.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastDrill {
    /// The drill.
    pub drill_id: Uuid,
    /// The snapshot that it restored.
    pub snapshot_id: Uuid,
    /// `passed` or `failed`.
    pub outcome: String,
    /// Why it failed.
    pub failure_code: Option<String>,
    /// When it ended.
    #[serde(deserialize_with = "instant")]
    pub finished_at: WireTimestamp,
}

/// One kept snapshot of a mirror.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    /// The snapshot.
    pub snapshot_id: Uuid,
    /// When it was built.
    #[serde(deserialize_with = "instant")]
    pub created_at: WireTimestamp,
    /// The state of the snapshot.
    pub state: String,
    /// All its bytes, with the LFS objects and without the manifest.
    pub size_bytes: u64,
    /// Whether it has LFS objects.
    pub includes_lfs: bool,
    /// Its newest check, passed or failed.
    pub last_check: Option<LastCheck>,
    /// Its copy, when it is complete in an S3 storage.
    pub last_copy: Option<OffHostCopy>,
    /// Its newest restore drill, passed or failed.
    pub last_drill: Option<LastDrill>,
    /// What protects it from deletion now, the oldest first.
    pub pins: Vec<Pin>,
}

/// An active protection of a snapshot. The words that an operator gave are not for users.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pin {
    /// The pin, which the command of the operator releases.
    pub pin_id: Uuid,
    /// `operator`, `user` or `replaced_history`.
    pub source: String,
    /// Since when it protects the snapshot.
    #[serde(deserialize_with = "instant")]
    pub pinned_at: WireTimestamp,
}

/// One restore drill with its result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Drill {
    /// The drill.
    pub drill_id: Uuid,
    /// The mirror whose snapshot it restored.
    pub mirror_id: Uuid,
    /// `repository` or `wiki`.
    pub kind: String,
    /// `owner/name`, when the policy named it.
    pub full_name: Option<String>,
    /// The snapshot that it restored.
    pub snapshot_id: Uuid,
    /// `local` or `replica`, the storage that the bytes came from.
    pub source: String,
    /// `passed` or `failed`.
    pub outcome: String,
    /// Why it failed.
    pub failure_code: Option<String>,
    /// The number of refs in the manifest.
    pub expected_refs: u64,
    /// The number of refs in the restored repository.
    pub restored_refs: u64,
    /// Whether the LFS objects came back. Null when the snapshot has none.
    pub lfs_restored: Option<bool>,
    /// When it began.
    #[serde(deserialize_with = "instant")]
    pub started_at: WireTimestamp,
    /// When it ended.
    #[serde(deserialize_with = "instant")]
    pub finished_at: WireTimestamp,
}

/// The targets of the user `$1`.
const OWN: &str = "own as (
    select targets.* from git_vault.target_users
    join git_vault.targets using (target_id)
    where user_id = $1
    union all
    select wikis.* from git_vault.target_users
    join git_vault.targets wikis on wikis.parent_target_id = target_users.target_id
    where user_id = $1)";

/// The policy of a target. The policy of a repository also governs its wiki.
const POLICY: &str = "select * from git_vault.desired_state_revisions
    where target_id = coalesce(own.parent_target_id, own.target_id)
    order by policy_revision desc limit 1";

impl Database {
    /// The mirrors of `user`, the newest first.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the database cannot answer.
    pub async fn mirrors_page(
        &self,
        user: Uuid,
        after: Option<PageKey>,
        limit: u8,
    ) -> Result<Page<Mirror>, VaultError> {
        let rows = self.mirrors(user, None, after, limit).await?;
        Ok(page(rows, limit))
    }

    /// One mirror of `user`, or nothing when it is missing or belongs to somebody else.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the database cannot answer.
    pub async fn mirror(&self, user: Uuid, mirror_id: Uuid) -> Result<Option<Mirror>, VaultError> {
        let rows = self.mirrors(user, Some(mirror_id), None, 1).await?;
        Ok(rows.into_iter().next().map(|(_at, _id, Json(item))| item))
    }

    async fn mirrors(
        &self,
        user: Uuid,
        only: Option<Uuid>,
        after: Option<PageKey>,
        limit: u8,
    ) -> Result<Vec<Row<Mirror>>, VaultError> {
        let statement = format!(
            "with {OWN}, page as (
                 select * from own
                 where ($2::uuid is null or target_id = $2)
                   and ($3::bigint is null or (created_at, target_id)
                        < (timestamptz 'epoch' + $3 * interval '1 microsecond', $4::uuid))
                 order by created_at desc, target_id desc
                 limit $5
             )
             select {at}, own.target_id, jsonb_build_object(
                 'mirror_id', own.target_id,
                 'kind', own.target_kind,
                 'parent_mirror_id', own.parent_target_id,
                 'repository_id', substring(own.external_repository_id
                                            from '^repository:([0-9a-f-]{{36}})$'),
                 'full_name', policy.repository_owner || '/' || policy.repository_name,
                 'state', own.status,
                 'failure_code', own.degraded_reason,
                 'policy', jsonb_build_object(
                     'level', policy.preservation_level,
                     'cadence', policy.mirror_cadence,
                     'pinned', policy.pinned,
                     'include_wiki', policy.include_wiki,
                     'include_releases', policy.include_releases,
                     'include_issues', policy.include_issues),
                 'added_at', {at},
                 'size_bytes', mirrors.bytes_on_disk,
                 'last_fetch_at', {fetched},
                 'last_snapshot', latest.item,
                 'last_check', checked.item,
                 'last_verified_snapshot', verified.item,
                 'last_copy', copied.item,
                 'last_drill', drilled.item)
             from page own
             left join git_vault.mirrors on mirrors.target_id = own.target_id
             cross join lateral ({POLICY}) policy
             left join lateral ({LATEST}) latest on true
             left join lateral ({CHECKED}) checked on true
             left join lateral ({VERIFIED}) verified on true
             left join lateral ({COPIED}) copied on true
             left join lateral ({DRILLED}) drilled on true
             order by own.created_at desc, own.target_id desc",
            at = micros("own.created_at"),
            fetched = micros("mirrors.last_fetch_at"),
            LATEST = last_snapshot(),
            CHECKED = last_check(OF_MIRROR),
            VERIFIED = verified_snapshot(),
            COPIED = last_copy(OF_MIRROR),
            DRILLED = last_drill(OF_MIRROR),
        );
        sqlx::query_as(sqlx::AssertSqlSafe(statement))
            .bind(user)
            .bind(only)
            .bind(after.map(|key| key.at_micros))
            .bind(after.map(|key| key.id))
            .bind(i64::from(limit) + 1)
            .fetch_all(self.pool())
            .await
            .map_err(|error| classify_status_update_failure(&error))
    }

    /// The kept snapshots of one mirror of `user`, the newest first, or nothing when the mirror is
    /// missing or belongs to somebody else.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the database cannot answer.
    pub async fn snapshots_page(
        &self,
        user: Uuid,
        mirror_id: Uuid,
        after: Option<PageKey>,
        limit: u8,
    ) -> Result<Option<Page<Snapshot>>, VaultError> {
        let exists = format!("with {OWN} select exists (select 1 from own where target_id = $2)");
        let exists: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(exists))
            .bind(user)
            .bind(mirror_id)
            .fetch_one(self.pool())
            .await
            .map_err(|error| classify_status_update_failure(&error))?;
        if !exists {
            return Ok(None);
        }
        let statement = format!(
            "select {at}, own.snapshot_id, jsonb_build_object(
                 'snapshot_id', own.snapshot_id,
                 'created_at', {at},
                 'state', own.status,
                 'size_bytes', (select {SIZE} from git_vault.snapshots where {OF_SNAPSHOT}),
                 'includes_lfs', own.includes_lfs,
                 'last_check', checked.item,
                 'last_copy', copied.item,
                 'last_drill', drilled.item,
                 'pins', (select coalesce(jsonb_agg(jsonb_build_object(
                                  'pin_id', pin_id, 'source', source, 'pinned_at', {pinned})
                                  order by pinned_at, pin_id), '[]')
                          from git_vault.snapshot_pins
                          where snapshot_pins.snapshot_id = own.snapshot_id
                            and revoked_at is null))
             from (select * from git_vault.snapshots
                   where target_id = $1 and {LIVE}
                     and ($2::bigint is null or (created_at, snapshot_id)
                          < (timestamptz 'epoch' + $2 * interval '1 microsecond', $3::uuid))
                   order by created_at desc, snapshot_id desc
                   limit $4) own
             left join lateral ({CHECKED}) checked on true
             left join lateral ({COPIED}) copied on true
             left join lateral ({DRILLED}) drilled on true
             order by own.created_at desc, own.snapshot_id desc",
            at = micros("own.created_at"),
            pinned = micros("pinned_at"),
            CHECKED = last_check(OF_SNAPSHOT),
            COPIED = last_copy(OF_SNAPSHOT),
            DRILLED = last_drill(OF_SNAPSHOT),
        );
        let rows = sqlx::query_as(sqlx::AssertSqlSafe(statement))
            .bind(mirror_id)
            .bind(after.map(|key| key.at_micros))
            .bind(after.map(|key| key.id))
            .bind(i64::from(limit) + 1)
            .fetch_all(self.pool())
            .await
            .map_err(|error| classify_status_update_failure(&error))?;
        Ok(Some(page(rows, limit)))
    }

    /// How many mirrors of `user` are in each state. A state without one is there with 0.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the database cannot answer.
    pub async fn mirror_states(
        &self,
        user: Uuid,
    ) -> Result<BTreeMap<&'static str, u64>, VaultError> {
        let statement = format!("with {OWN} select status, count(*) from own group by status");
        let rows: Vec<(String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(statement))
            .bind(user)
            .fetch_all(self.pool())
            .await
            .map_err(|error| classify_status_update_failure(&error))?;
        let mut states: BTreeMap<_, _> = TargetStatus::ALL
            .iter()
            .map(|status| (status.as_str(), 0))
            .collect();
        for (status, count) in rows {
            if let Some(entry) = states.get_mut(status.as_str()) {
                *entry = u64::try_from(count).unwrap_or(0);
            }
        }
        Ok(states)
    }

    /// The restore drills of the mirrors of `user`, the newest first.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the database cannot answer.
    pub async fn drills_page(
        &self,
        user: Uuid,
        after: Option<PageKey>,
        limit: u8,
    ) -> Result<Page<Drill>, VaultError> {
        let statement = format!(
            "with {OWN}
             select {finished}, drill.drill_id, jsonb_build_object(
                 'drill_id', drill.drill_id,
                 'mirror_id', own.target_id,
                 'kind', own.target_kind,
                 'full_name', policy.repository_owner || '/' || policy.repository_name,
                 'snapshot_id', drill.snapshot_id,
                 'source', drill.source_kind,
                 'outcome', drill.outcome,
                 'failure_code', drill.failure_class,
                 'expected_refs', drill.expected_ref_count,
                 'restored_refs', drill.observed_ref_count,
                 'lfs_restored', drill.lfs_restored,
                 'started_at', {started},
                 'finished_at', {finished})
             from git_vault.restore_drills drill
             join git_vault.snapshots using (snapshot_id)
             join own using (target_id)
             cross join lateral ({POLICY}) policy
             where $2::bigint is null or (drill.finished_at, drill.drill_id)
                   < (timestamptz 'epoch' + $2 * interval '1 microsecond', $3::uuid)
             order by drill.finished_at desc, drill.drill_id desc
             limit $4",
            started = micros("drill.started_at"),
            finished = micros("drill.finished_at"),
        );
        let rows = sqlx::query_as(sqlx::AssertSqlSafe(statement))
            .bind(user)
            .bind(after.map(|key| key.at_micros))
            .bind(after.map(|key| key.id))
            .bind(i64::from(limit) + 1)
            .fetch_all(self.pool())
            .await
            .map_err(|error| classify_status_update_failure(&error))?;
        Ok(page(rows, limit))
    }
}

/// The time and the identifier of the key, and the document.
type Row<T> = (i64, Uuid, Json<T>);

/// The query asks for one row more than the page has, so a further row means a further page.
fn page<T>(mut rows: Vec<Row<T>>, limit: u8) -> Page<T> {
    let more = rows.len() > usize::from(limit);
    rows.truncate(usize::from(limit));
    let next = rows
        .last()
        .filter(|_last| more)
        .map(|&(at_micros, id, _)| PageKey { at_micros, id });
    Page {
        items: rows
            .into_iter()
            .map(|(_at, _id, Json(item))| item)
            .collect(),
        next,
    }
}

/// A time as a whole number, so that no session setting of the database changes it.
fn micros(column: &str) -> String {
    format!("(extract(epoch from {column}) * 1000000)::bigint")
}

/// The conditions that choose the snapshots of one mirror, and one snapshot.
const OF_MIRROR: &str = "snapshots.target_id = own.target_id";
const OF_SNAPSHOT: &str = "snapshots.snapshot_id = own.snapshot_id";

/// The bytes of a snapshot. The manifest is evidence about them and does not count.
const SIZE: &str = "(select coalesce(sum(size_bytes), 0)::bigint
    from git_vault.snapshot_artifacts artifact
    where artifact.snapshot_id = snapshots.snapshot_id and artifact.kind <> 'manifest')";

fn last_snapshot() -> String {
    format!(
        "select jsonb_build_object(
             'snapshot_id', snapshots.snapshot_id,
             'created_at', {created},
             'size_bytes', {SIZE},
             'includes_lfs', snapshots.includes_lfs) as item
         from git_vault.snapshots
         where {OF_MIRROR} and snapshots.{LIVE}
         order by snapshots.created_at desc, snapshots.snapshot_id desc
         limit 1",
        created = micros("snapshots.created_at"),
    )
}

fn verified_snapshot() -> String {
    format!(
        "select jsonb_build_object(
             'snapshot_id', snapshots.snapshot_id,
             'created_at', {created},
             'verified_at', {verified},
             'size_bytes', {SIZE},
             'includes_lfs', snapshots.includes_lfs) as item
         from git_vault.snapshots
         cross join lateral (
             select outcome, finished_at from git_vault.integrity_checks
             where integrity_checks.snapshot_id = snapshots.snapshot_id
             order by finished_at desc, check_id desc limit 1) checked
         where {OF_MIRROR} and snapshots.{LIVE} and checked.outcome = 'passed'
         order by snapshots.created_at desc, snapshots.snapshot_id desc
         limit 1",
        created = micros("snapshots.created_at"),
        verified = micros("checked.finished_at"),
    )
}

/// The newest check, passed or failed.
fn last_check(scope: &str) -> String {
    format!(
        "select jsonb_build_object(
             'snapshot_id', checks.snapshot_id,
             'outcome', checks.outcome,
             'failure_code', checks.failure_class,
             'finished_at', {finished}) as item
         from git_vault.integrity_checks checks
         join git_vault.snapshots using (snapshot_id)
         where {scope}
         order by checks.finished_at desc, checks.check_id desc
         limit 1",
        finished = micros("checks.finished_at"),
    )
}

/// A copy counts only when every object of the snapshot is at the same S3 storage.
fn last_copy(scope: &str) -> String {
    format!(
        "select jsonb_build_object(
             'snapshot_id', snapshots.snapshot_id,
             'copied_at', {copied},
             'verified_at', {verified}) as item
         from git_vault.snapshots
         cross join git_vault.replica_targets replica
         cross join lateral (
             select count(*) as objects, count(placement.placement_id) as placed,
                    max(placement.first_placed_at) as copied_at,
                    min(placement.last_verified_at) as verified_at
             from git_vault.snapshot_artifacts artifact
             left join git_vault.replica_placements placement
               on placement.artifact_id = artifact.artifact_id
              and placement.replica_target_id = replica.replica_target_id
             where artifact.snapshot_id = snapshots.snapshot_id) copy
         where {scope} and snapshots.{LIVE}
           and replica.enabled and copy.objects > 0 and copy.placed = copy.objects
         order by snapshots.created_at desc, snapshots.snapshot_id desc, copy.copied_at desc
         limit 1",
        copied = micros("copy.copied_at"),
        verified = micros("copy.verified_at"),
    )
}

/// The newest drill, passed or failed.
fn last_drill(scope: &str) -> String {
    format!(
        "select jsonb_build_object(
             'drill_id', drill.drill_id,
             'snapshot_id', drill.snapshot_id,
             'outcome', drill.outcome,
             'failure_code', drill.failure_class,
             'finished_at', {finished}) as item
         from git_vault.restore_drills drill
         join git_vault.snapshots using (snapshot_id)
         where {scope}
         order by drill.finished_at desc, drill.drill_id desc
         limit 1",
        finished = micros("drill.finished_at"),
    )
}

fn instant<'de, D: Deserializer<'de>>(from: D) -> Result<WireTimestamp, D::Error> {
    let micros = i64::deserialize(from)?;
    jiff::Timestamp::from_microsecond(micros)
        .map(WireTimestamp::from_jiff)
        .map_err(D::Error::custom)
}

fn optional_instant<'de, D: Deserializer<'de>>(from: D) -> Result<Option<WireTimestamp>, D::Error> {
    #[derive(Deserialize)]
    struct Instant(#[serde(deserialize_with = "instant")] WireTimestamp);
    Ok(Option::<Instant>::deserialize(from)?.map(|Instant(at)| at))
}
