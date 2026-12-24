//! The one way to move the state of a target: the write, its reason and its event together.

use ratatoskr_vault_core::error::{FailureClass, VaultError};
use ratatoskr_vault_core::target_state::{TargetStatus, Transition};
use uuid::Uuid;

use crate::{Database, classify_status_update_failure};

impl Database {
    /// Moves one target and writes `vault.target.state_changed.v1` in the same transaction.
    ///
    /// Deliberately no transition logic of its own: the guard is database-side (`schema.sql`),
    /// so this op and a manual UPDATE meet exactly the same rule. A write of the same status
    /// changes the reason only and emits nothing.
    ///
    /// # Errors
    ///
    /// [`VaultError::IllegalTransition`] naming both statuses when the guard refuses the move;
    /// [`VaultError::StorageFailed`] when anything else fails, with the underlying error logged.
    pub async fn set_target_status(
        &self,
        target_id: Uuid,
        status: TargetStatus,
        degraded_reason: Option<FailureClass>,
    ) -> Result<(), VaultError> {
        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(|err| classify_status_update_failure(&err))?;
        let Some(from) = locked_status(&mut tx, target_id).await? else {
            return Err(VaultError::InvalidDelivery { field: "target_id" });
        };
        move_target(&mut tx, target_id, Some(from), status, degraded_reason).await?;
        tx.commit()
            .await
            .map_err(|err| classify_status_update_failure(&err))
    }
}

/// Reads the status and keeps the row locked until the transaction ends.
pub(crate) async fn locked_status(
    connection: &mut sqlx::PgConnection,
    target_id: Uuid,
) -> Result<Option<TargetStatus>, VaultError> {
    let stored: Option<String> =
        sqlx::query_scalar("select status from git_vault.targets where target_id = $1 for update")
            .bind(target_id)
            .fetch_optional(connection)
            .await
            .map_err(|err| classify_status_update_failure(&err))?;
    stored
        .map(|word| {
            TargetStatus::ALL
                .into_iter()
                .find(|status| status.as_str() == word)
                .ok_or(VaultError::StorageFailed)
        })
        .transpose()
}

/// Writes one move and its event. `from` is what [`locked_status`] read, or nothing for a target
/// that this transaction created.
pub(crate) async fn move_target(
    connection: &mut sqlx::PgConnection,
    target_id: Uuid,
    from: Option<TargetStatus>,
    to: TargetStatus,
    degraded_reason: Option<FailureClass>,
) -> Result<(), VaultError> {
    let reason = degraded_reason
        .filter(|_| to == TargetStatus::Degraded)
        .map(FailureClass::code);
    if from.is_some() {
        sqlx::query(
            "update git_vault.targets
             set status = $2, degraded_reason = $3, updated_at = now() where target_id = $1",
        )
        .bind(target_id)
        .bind(to.as_str())
        .bind(reason)
        .execute(&mut *connection)
        .await
        .map_err(|err| classify_status_update_failure(&err))?;
    }
    if from == Some(to) {
        return Ok(());
    }
    sqlx::query(
        "insert into git_vault.events
             (event_id, event_type, aggregate_type, aggregate_id, payload, recorded_at)
         select $1, 'vault.target.state_changed.v1', 'target', $2::text,
                jsonb_build_object('target_id', $2::text, 'from_status', $3::text,
                                   'to_status', $4::text, 'degraded_reason', $5::text,
                                   'policy_revision', governing.policy_revision,
                                   'correlation_id', governing.correlation_id),
                now()
         from (select 1) as one
         left join lateral (
             select policy_revision, correlation_id from git_vault.desired_state_revisions
             where target_id = $6 order by policy_revision desc limit 1
         ) as governing on true",
    )
    .bind(Uuid::now_v7())
    .bind(target_id.to_string())
    .bind(from.map(TargetStatus::as_str))
    .bind(to.as_str())
    .bind(reason)
    .bind(target_id)
    .execute(connection)
    .await
    .map(|_| ())
    .map_err(|err| classify_status_update_failure(&err))
}

/// Moves a target to the state of a verdict, over `verifying` when there is no direct way. A state
/// from which neither way is legal belongs to somebody else, so it stays.
pub(crate) async fn settle_target(
    connection: &mut sqlx::PgConnection,
    target_id: Uuid,
    from: TargetStatus,
    to: TargetStatus,
    degraded_reason: Option<FailureClass>,
) -> Result<(), VaultError> {
    if from == to || Transition::is_legal(from, to) {
        return move_target(connection, target_id, Some(from), to, degraded_reason).await;
    }
    let between = TargetStatus::Verifying;
    if Transition::is_legal(from, between) && Transition::is_legal(between, to) {
        move_target(connection, target_id, Some(from), between, None).await?;
        move_target(connection, target_id, Some(between), to, degraded_reason).await?;
    }
    Ok(())
}
