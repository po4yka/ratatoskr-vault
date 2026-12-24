//! The desired-state revisions of a target: how one is written, and which one governs.

use ratatoskr_vault_core::delivery::{Cadence, RepositorySource, ValidatedDelivery};
use ratatoskr_vault_core::error::VaultError;
use sqlx::Row as _;
use sqlx::postgres::PgRow;
use uuid::Uuid;

use crate::{Database, classify_status_update_failure};

/// The one revision that governs a target's reconciliation, as planning may consume it.
///
/// The flags stay plain bools because the database columns are NOT NULL; they mirror the
/// desired-state contract's independent toggles one-to-one.
#[expect(
    clippy::struct_excessive_bools,
    reason = "four independent contract flags map straight onto four independent columns"
)]
#[derive(Debug, Clone, PartialEq)]
pub struct GoverningPolicy {
    /// The target this record governs.
    pub target_id: Uuid,
    /// The governing revision number.
    pub policy_revision: i64,
    /// Preservation level exactly as recorded.
    pub preservation_level: String,
    /// Whether the target resists automatic exclusion.
    pub pinned: bool,
    /// Whether the wiki repository is included.
    pub include_wiki: bool,
    /// Whether releases and their assets are included.
    pub include_releases: bool,
    /// Whether issues and comments are included.
    pub include_issues: bool,
    /// The correlation identifier of the governing delivery, verbatim.
    pub correlation_id: String,
    /// Where the repository is, when a delivery named it.
    pub source: Option<RepositorySource>,
    /// How often the mirror is refreshed.
    pub cadence: Cadence,
    /// The size that the producer expects, in bytes.
    pub size_hint_bytes: Option<u64>,
}

impl Database {
    /// Reads the one revision that governs a target's reconciliation.
    ///
    /// Governance is read-time and number-based (design D3): the maximum delivered revision
    /// rules regardless of arrival order, while every stale row stays as evidence.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] for infrastructure failures, logged.
    pub async fn governing_policy(
        &self,
        target_id: Uuid,
    ) -> Result<Option<GoverningPolicy>, VaultError> {
        let row = sqlx::query(
            "select * from git_vault.desired_state_revisions
             where target_id = $1
             order by policy_revision desc
             limit 1",
        )
        .bind(target_id)
        .fetch_optional(self.pool())
        .await
        .map_err(|err| classify_status_update_failure(&err))?;
        row.map(|row| governing(&row).map_err(|err| classify_status_update_failure(&err)))
            .transpose()
    }
}

fn governing(row: &PgRow) -> Result<GoverningPolicy, sqlx::Error> {
    let owner: Option<String> = row.try_get("repository_owner")?;
    let name: Option<String> = row.try_get("repository_name")?;
    let cadence: String = row.try_get("mirror_cadence")?;
    let size: Option<i64> = row.try_get("size_hint_bytes")?;
    Ok(GoverningPolicy {
        target_id: row.try_get("target_id")?,
        policy_revision: row.try_get("policy_revision")?,
        preservation_level: row.try_get("preservation_level")?,
        pinned: row.try_get("pinned")?,
        include_wiki: row.try_get("include_wiki")?,
        include_releases: row.try_get("include_releases")?,
        include_issues: row.try_get("include_issues")?,
        correlation_id: row.try_get("correlation_id")?,
        source: match (owner, name) {
            (Some(owner), Some(name)) => Some(RepositorySource { owner, name }),
            _ => None,
        },
        cadence: Cadence::from_word(&cadence).unwrap_or_default(),
        size_hint_bytes: size.and_then(|bytes| u64::try_from(bytes).ok()),
    })
}

/// Appends one revision as evidence. A revision number that the target already has is left as it is.
pub(crate) async fn insert_revision(
    connection: &mut sqlx::PgConnection,
    target_id: Uuid,
    policy_revision: i64,
    delivery: &ValidatedDelivery,
    delivered_by: Option<&str>,
) -> Result<(), VaultError> {
    let repository = &delivery.repository;
    let source = repository.source.as_ref();
    sqlx::query(
        "insert into git_vault.desired_state_revisions
             (revision_id, target_id, policy_revision, preservation_level, pinned,
              include_wiki, include_releases, include_issues,
              correlation_id, source, repository_owner, repository_name, mirror_cadence, size_hint_bytes, received_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, now())
         on conflict do nothing",
    )
    .bind(Uuid::now_v7())
    .bind(target_id)
    .bind(policy_revision)
    .bind(&delivery.preservation_level)
    .bind(delivery.pinned.unwrap_or(false))
    .bind(delivery.include_wiki.unwrap_or(false))
    .bind(delivery.include_releases.unwrap_or(false))
    .bind(delivery.include_issues.unwrap_or(false))
    .bind(&delivery.correlation_id)
    .bind(delivered_by)
    .bind(source.map(|source| source.owner.as_str()))
    .bind(source.map(|source| source.name.as_str()))
    .bind(repository.cadence.as_str())
    .bind(
        repository
            .size_hint_bytes
            .map(|bytes| i64::try_from(bytes).unwrap_or(i64::MAX)),
    )
    .execute(connection)
    .await
    .map(|_| ())
    .map_err(|err| classify_status_update_failure(&err))
}

/// Replaces the users who may see the target, when this revision governs it.
///
/// The users are personal data, so they are current state and no evidence: no earlier list stays.
pub(crate) async fn replace_users(
    connection: &mut sqlx::PgConnection,
    target_id: Uuid,
    policy_revision: i64,
    user_ids: &[Uuid],
) -> Result<(), VaultError> {
    sqlx::query(
        "with governs as (
             select max(policy_revision) = $2 as now from git_vault.desired_state_revisions
             where target_id = $1
         ), removed as (
             delete from git_vault.target_users
             where target_id = $1 and user_id <> all ($3) and (select now from governs)
         )
         insert into git_vault.target_users (target_id, user_id)
         select $1, user_id from unnest($3) as user_id where (select now from governs)
         on conflict do nothing",
    )
    .bind(target_id)
    .bind(policy_revision)
    .bind(user_ids)
    .execute(connection)
    .await
    .map(|_| ())
    .map_err(|err| classify_status_update_failure(&err))
}
