//! The first commits of the source, and what happens when none of them is known any more.

use ratatoskr_vault_core::alarm::replaced_history;
use ratatoskr_vault_core::error::VaultError;
use ratatoskr_vault_core::retention::PinSource;
use uuid::Uuid;

use crate::alarms::repository_name;
use crate::retention::insert_pin;
use crate::snapshot_work::LIVE;
use crate::{Database, classify_status_update_failure};

/// The words of the automatic pin.
const REASON: &str = "last snapshot before the source replaced its whole history";

impl Database {
    /// Stores the first commits of the history that the source has now, and returns whether the
    /// source replaced its whole history since the last snapshot.
    ///
    /// Then the last snapshot gets a pin, unless an earlier replacement already gave the target
    /// one, and the users of the target get a notification: for each new pin, and otherwise once in
    /// 30 days. All of it is one transaction.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when a statement fails.
    pub async fn note_history(
        &self,
        target_id: Uuid,
        first_commits: &[String],
    ) -> Result<bool, VaultError> {
        let mut tx = self.pool().begin().await.map_err(storage)?;
        let known: Option<(bool, bool)> = sqlx::query_as(
            "with known as (
                 select mirror_id, cardinality(first_commits) > 0 and not first_commits && $2 as gone,
                        coalesce(replaced_at < now() - interval '30 days', true) as quiet
                 from git_vault.mirrors where target_id = $1 for update
             )
             update git_vault.mirrors mirror set first_commits = $2
             from known where mirror.mirror_id = known.mirror_id
             returning gone, quiet",
        )
        .bind(target_id)
        .bind(first_commits)
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage)?;
        let Some((true, quiet)) = known else {
            tx.commit().await.map_err(storage)?;
            return Ok(false);
        };
        let active: Option<(Uuid, Uuid)> = sqlx::query_as(
            "select snapshot_id, pin_id from git_vault.snapshot_pins
             join git_vault.snapshots using (snapshot_id)
             where target_id = $1 and source = $2 and revoked_at is null
             order by pinned_at limit 1",
        )
        .bind(target_id)
        .bind(PinSource::ReplacedHistory.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage)?;
        let (pin, news) = match active {
            Some(pin) => (Some(pin), quiet),
            None => (protect_last(&mut tx, target_id).await?, true),
        };
        if let (Some((snapshot_id, pin_id)), true) = (pin, news) {
            sqlx::query("update git_vault.mirrors set replaced_at = now() where target_id = $1")
                .bind(target_id)
                .execute(&mut *tx)
                .await
                .map_err(storage)?;
            let users: Vec<Uuid> = sqlx::query_scalar(
                "select user_id from git_vault.targets
                 join git_vault.target_users
                   on target_users.target_id = coalesce(targets.parent_target_id, targets.target_id)
                 where targets.target_id = $1",
            )
            .bind(target_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(storage)?;
            let repository = repository_name(&mut tx, target_id).await?;
            for user in users {
                let event = replaced_history(user, repository.as_deref(), snapshot_id, pin_id);
                self.tell(&mut tx, event).await?;
            }
        }
        tx.commit().await.map_err(storage)?;
        Ok(true)
    }
}

/// Pins the newest snapshot, one that passed its last check before any other. Returns the snapshot
/// and the pin, or nothing when the target has no snapshot.
async fn protect_last(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    target_id: Uuid,
) -> Result<Option<(Uuid, Uuid)>, VaultError> {
    let last: Option<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "select snapshot_id from git_vault.snapshots
         where target_id = $1 and {LIVE}
         order by coalesce((select outcome = 'passed' from git_vault.integrity_checks
                            where integrity_checks.snapshot_id = snapshots.snapshot_id
                            order by finished_at desc, check_id desc limit 1), false) desc,
                  created_at desc, snapshot_id desc
         limit 1 for update"
    )))
    .bind(target_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(storage)?;
    let Some(snapshot_id) = last else {
        return Ok(None);
    };
    let source = PinSource::ReplacedHistory;
    let pin = insert_pin(tx, (target_id, snapshot_id), source, REASON, Uuid::now_v7()).await?;
    Ok(Some((snapshot_id, pin)))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "map_err owns the database diagnostic before replacing it with the public taxonomy"
)]
fn storage(error: sqlx::Error) -> VaultError {
    classify_status_update_failure(&error)
}
