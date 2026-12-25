//! What an operator sees of the snapshots of a repository and their pins.

use ratatoskr_vault_core::error::VaultError;
use uuid::Uuid;

use crate::snapshot_work::LIVE;
use crate::{Database, classify_status_update_failure};

/// One snapshot that still has its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedSnapshot {
    /// The snapshot.
    pub snapshot_id: Uuid,
    /// `repository` or `wiki`.
    pub kind: String,
    /// When it was built, in UTC.
    pub created_at: String,
    /// The active pins, the oldest first.
    pub pins: Vec<ListedPin>,
}

/// One active pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedPin {
    /// The pin.
    pub pin_id: Uuid,
    /// Who pinned.
    pub source: String,
    /// The reason that was given.
    pub reason: String,
}

impl Database {
    /// The targets that the latest policy names `owner/name`, with their wikis.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the query fails.
    pub async fn targets_named(&self, owner: &str, name: &str) -> Result<Vec<Uuid>, VaultError> {
        sqlx::query_scalar(
            "select targets.target_id from git_vault.targets
             join lateral (
                 select repository_owner, repository_name from git_vault.desired_state_revisions
                 where target_id = coalesce(targets.parent_target_id, targets.target_id)
                 order by policy_revision desc limit 1
             ) latest on true
             where lower(repository_owner) = lower($1) and lower(repository_name) = lower($2)
             order by targets.target_id",
        )
        .bind(owner)
        .bind(name)
        .fetch_all(self.pool())
        .await
        .map_err(storage)
    }

    /// The snapshots of these targets that still have their bytes, the newest first, with their
    /// active pins.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when a query fails.
    pub async fn listed_snapshots(
        &self,
        targets: &[Uuid],
    ) -> Result<Vec<ListedSnapshot>, VaultError> {
        type Row = (
            Uuid,
            String,
            String,
            Option<Uuid>,
            Option<String>,
            Option<String>,
        );
        let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select snapshots.snapshot_id, target_kind,
                    to_char(snapshots.created_at at time zone 'utc', 'YYYY-MM-DD HH24:MI'),
                    pin_id, source, source_reference
             from (select * from git_vault.snapshots where {LIVE}) snapshots
             join git_vault.targets using (target_id)
             left join git_vault.snapshot_pins pins
               on pins.snapshot_id = snapshots.snapshot_id and revoked_at is null
             where target_id = any($1)
             order by target_kind, snapshots.created_at desc, snapshots.snapshot_id, pinned_at"
        )))
        .bind(targets)
        .fetch_all(self.pool())
        .await
        .map_err(storage)?;
        let mut listed: Vec<ListedSnapshot> = Vec::new();
        for (snapshot_id, kind, created_at, pin_id, source, reason) in rows {
            let pin = pin_id.zip(source).zip(reason);
            let pin = pin.map(|((pin_id, source), reason)| ListedPin {
                pin_id,
                source,
                reason,
            });
            match listed.last_mut() {
                Some(last) if last.snapshot_id == snapshot_id => last.pins.extend(pin),
                _ => listed.push(ListedSnapshot {
                    snapshot_id,
                    kind,
                    created_at,
                    pins: pin.into_iter().collect(),
                }),
            }
        }
        Ok(listed)
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "map_err owns the database diagnostic before replacing it with the public taxonomy"
)]
fn storage(error: sqlx::Error) -> VaultError {
    classify_status_update_failure(&error)
}
