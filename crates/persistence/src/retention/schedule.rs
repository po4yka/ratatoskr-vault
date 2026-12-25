//! One pass of the retention rules over the snapshots of a target: what to plan, what to call off
//! and what is due.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use ratatoskr_vault_core::error::VaultError;
use ratatoskr_vault_core::retention::{
    DecisionReason, PinSource, RetentionPolicy, RetentionSnapshot, SnapshotDecision,
    evaluate_retention,
};
use sqlx::Row as _;
use uuid::Uuid;

use super::{
    AuditEntry, DeletionPlanOutcome, DeletionPlanRequest, RetentionCandidateClassification,
    RetentionCandidateEvidence, RetentionEvaluationMode, RetentionEvaluationOutcome,
    RetentionEvaluationRequest, append_audit, checked_epoch, storage_failure,
};
use crate::Database;

/// The result of one pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionPass {
    /// The plans whose grace has ended, the oldest first.
    pub due: Vec<Uuid>,
    /// The time until the next snapshot is old enough or the next plan is due. Nothing when no such
    /// time is known.
    pub next: Option<Duration>,
}

impl Database {
    /// Applies the retention rules to the snapshots of one target.
    ///
    /// Plans a deletion for each snapshot that the rules release, and calls off each plan whose
    /// snapshot they protect again. It never plans the deletion of a mirror. The caller holds the
    /// lease of the target.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when a query or a write fails, and
    /// [`VaultError::InvalidDelivery`] for a policy outside its bounds.
    pub async fn apply_retention(
        &self,
        target_id: Uuid,
        policy: RetentionPolicy,
    ) -> Result<RetentionPass, VaultError> {
        let now: i64 = sqlx::query_scalar("select extract(epoch from now())::bigint")
            .fetch_one(self.pool())
            .await
            .map_err(storage_failure)?;
        let now = u64::try_from(now).map_err(|_| VaultError::StorageFailed)?;
        let snapshots = self.retention_snapshots(target_id).await?;
        let decisions = evaluate_retention(&snapshots, policy, now);
        let by_id: BTreeMap<Uuid, &RetentionSnapshot> = snapshots
            .iter()
            .map(|snapshot| (snapshot.snapshot_id, snapshot))
            .collect();
        let mut released = Vec::new();
        for decision in &decisions {
            let planned = by_id
                .get(&decision.snapshot_id)
                .is_some_and(|snapshot| snapshot.deletion_not_before_epoch_seconds.is_some());
            match (decision.reason, planned) {
                (DecisionReason::EligibleOrdinary, false) => released.push(decision.snapshot_id),
                (DecisionReason::EligibleOrdinary, true) | (_, false) => {}
                (reason, true) => {
                    self.call_off_plan(target_id, decision.snapshot_id, reason)
                        .await?;
                }
            }
        }
        if !released.is_empty() {
            self.plan_released(target_id, policy, now, &by_id, &decisions, &released)
                .await?;
        }
        self.retention_pass(target_id, policy).await
    }

    /// Stores one evaluation and a plan for each released snapshot. A pass that releases nothing
    /// stores nothing, because the rows are append-only and there is one pass for each target and
    /// day.
    async fn plan_released(
        &self,
        target_id: Uuid,
        policy: RetentionPolicy,
        now: u64,
        snapshots: &BTreeMap<Uuid, &RetentionSnapshot>,
        decisions: &[SnapshotDecision],
        released: &[Uuid],
    ) -> Result<(), VaultError> {
        let correlation_id = Uuid::now_v7();
        let candidates = decisions
            .iter()
            .filter_map(|decision| {
                let snapshot = snapshots.get(&decision.snapshot_id)?;
                Some(RetentionCandidateEvidence {
                    snapshot_id: decision.snapshot_id,
                    classification: match snapshot.deletion_not_before_epoch_seconds {
                        Some(deadline) if deadline > now => {
                            RetentionCandidateClassification::GraceActive
                        }
                        _ => decision.reason.into(),
                    },
                    pin_sources: snapshot.active_pins.iter().copied().collect(),
                    target_inactive: snapshot.target_inactive,
                    estimated_bytes: snapshot.estimated_bytes,
                    deletion_not_before_epoch_seconds: snapshot.deletion_not_before_epoch_seconds,
                })
            })
            .collect();
        let evaluation_id = self
            .record_retention_evaluation(&RetentionEvaluationRequest {
                target_id,
                policy_id: self.retention_policy_id(policy).await?,
                policy,
                mode: RetentionEvaluationMode::Scheduled,
                required_bytes: None,
                outcome: RetentionEvaluationOutcome::Selected,
                correlation_id,
                evaluated_at_epoch_seconds: now,
                candidates,
            })
            .await?;
        for snapshot_id in released {
            let outcome = self
                .create_deletion_plan(DeletionPlanRequest {
                    evaluation_id,
                    target_id,
                    snapshot_id: *snapshot_id,
                    tombstone_id: None,
                    automatic: true,
                    estimated_bytes: snapshots
                        .get(snapshot_id)
                        .map_or(0, |snapshot| snapshot.estimated_bytes),
                    correlation_id,
                })
                .await?;
            if let DeletionPlanOutcome::Created(plan_id) = outcome {
                tracing::info!(%target_id, %snapshot_id, %plan_id, "a snapshot will be deleted");
            }
        }
        Ok(())
    }

    /// The row of these windows. A changed configuration makes another row, so that each evaluation
    /// keeps the windows that it used.
    async fn retention_policy_id(&self, policy: RetentionPolicy) -> Result<Uuid, VaultError> {
        let name = format!(
            "keep-{}-age-{}-grace-{}",
            policy.keep_last_restorable, policy.minimum_age_seconds, policy.grace_seconds
        );
        let keep = i32::try_from(policy.keep_last_restorable).map_err(|_| {
            VaultError::InvalidDelivery {
                field: "retention_policy",
            }
        })?;
        sqlx::query(
            "insert into git_vault.retention_policies
                 (policy_id, name, minimum_age_seconds, grace_seconds, keep_last_restorable,
                  created_at)
             values ($1, $2, $3, $4, $5, now()) on conflict (name) do nothing",
        )
        .bind(Uuid::now_v7())
        .bind(&name)
        .bind(checked_epoch(policy.minimum_age_seconds)?)
        .bind(checked_epoch(policy.grace_seconds)?)
        .bind(keep)
        .execute(self.pool())
        .await
        .map_err(storage_failure)?;
        sqlx::query_scalar("select policy_id from git_vault.retention_policies where name = $1")
            .bind(&name)
            .fetch_one(self.pool())
            .await
            .map_err(storage_failure)
    }

    /// The snapshots that still stand for stored bytes, with the evidence that the rules read.
    async fn retention_snapshots(
        &self,
        target_id: Uuid,
    ) -> Result<Vec<RetentionSnapshot>, VaultError> {
        let rows = sqlx::query(
            "with live as (
                 select snapshot_id, mirror_id, created_at,
                        coalesce((
                            select outcome = 'passed' from git_vault.integrity_checks
                            where integrity_checks.snapshot_id = snapshots.snapshot_id
                            order by finished_at desc, check_id desc limit 1), false) as verified,
                        coalesce((
                            select outcome = 'passed' from git_vault.restore_drills
                            where restore_drills.snapshot_id = snapshots.snapshot_id
                            order by finished_at desc, drill_id desc limit 1), false) as drilled
                 from git_vault.snapshots
                 where target_id = $1
                   and status not in ('failed', 'quarantined', 'expired', 'deleted')
             ), last_copies as (
                 select distinct on (replica.replica_target_id) live.snapshot_id
                 from live cross join git_vault.replica_targets replica
                 where replica.enabled and live.verified and not exists (
                     select 1 from git_vault.snapshot_artifacts artifact
                     where artifact.snapshot_id = live.snapshot_id and not exists (
                         select 1 from git_vault.replica_placements placement
                         where placement.artifact_id = artifact.artifact_id
                           and placement.replica_target_id = replica.replica_target_id))
                 order by replica.replica_target_id, live.created_at desc, live.snapshot_id desc
             )
             select live.snapshot_id, live.mirror_id, live.verified,
                    live.verified and live.drilled as restorable,
                    extract(epoch from live.created_at)::bigint as created_at,
                    live.snapshot_id in (select snapshot_id from last_copies) as last_copy,
                    array(select distinct source from git_vault.snapshot_pins
                          where snapshot_pins.snapshot_id = live.snapshot_id
                            and revoked_at is null) as pins,
                    (select coalesce(sum(size_bytes), 0)::bigint
                     from git_vault.snapshot_artifacts
                     where snapshot_artifacts.snapshot_id = live.snapshot_id
                       and kind <> 'manifest') as bytes,
                    (select extract(epoch from not_before)::bigint from git_vault.deletion_plans
                     where deletion_plans.snapshot_id = live.snapshot_id
                       and deletion_plans.status = 'planned') as deadline
             from live",
        )
        .bind(target_id)
        .fetch_all(self.pool())
        .await
        .map_err(storage_failure)?;
        rows.iter().map(snapshot_of).collect()
    }

    async fn call_off_plan(
        &self,
        target_id: Uuid,
        snapshot_id: Uuid,
        reason: DecisionReason,
    ) -> Result<(), VaultError> {
        let mut transaction = self.pool().begin().await.map_err(storage_failure)?;
        let plan: Option<(Uuid, Uuid)> = sqlx::query_as(
            "update git_vault.deletion_plans set status = 'cancelled', cancelled_at = now()
             where snapshot_id = $1 and automatic and tombstone_id is null and status = 'planned'
             returning plan_id, correlation_id",
        )
        .bind(snapshot_id)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(storage_failure)?;
        if let Some((plan_id, correlation_id)) = plan {
            append_audit(
                &mut transaction,
                AuditEntry {
                    target_id,
                    snapshot_id: Some(snapshot_id),
                    evaluation_id: None,
                    plan_id: Some(plan_id),
                    event_kind: "plan",
                    reason: RetentionCandidateClassification::from(reason).as_str(),
                    outcome: "cancelled",
                    correlation_id,
                },
            )
            .await?;
        }
        transaction.commit().await.map_err(storage_failure)
    }

    /// What is due now, and when something is due next. A plan that waits only for a copy target
    /// that the configuration no longer has is not due: Vault cannot delete there.
    async fn retention_pass(
        &self,
        target_id: Uuid,
        policy: RetentionPolicy,
    ) -> Result<RetentionPass, VaultError> {
        let due = sqlx::query_scalar(
            "select plan_id from git_vault.deletion_plans plan
             where target_id = $1 and tombstone_id is null and not_before <= now()
               and (status in ('planned', 'local_deleting')
                    or (status = 'replica_deleting' and not exists (
                        select 1 from git_vault.snapshot_artifacts
                        join git_vault.replica_placements using (artifact_id)
                        join git_vault.replica_targets using (replica_target_id)
                        where snapshot_artifacts.snapshot_id = plan.snapshot_id
                          and not replica_targets.enabled)))
             order by not_before, plan_id",
        )
        .bind(target_id)
        .fetch_all(self.pool())
        .await
        .map_err(storage_failure)?;
        let next: Option<i64> = sqlx::query_scalar(
            "select ceil(extract(epoch from min(at) - now()))::bigint from (
                 select created_at + $2 * interval '1 second' as at from git_vault.snapshots
                 where target_id = $1
                   and status not in ('failed', 'quarantined', 'expired', 'deleted')
                 union all
                 select not_before from git_vault.deletion_plans
                 where target_id = $1 and status = 'planned' and tombstone_id is null
             ) as times where at > now()",
        )
        .bind(target_id)
        .bind(checked_epoch(policy.minimum_age_seconds)?)
        .fetch_one(self.pool())
        .await
        .map_err(storage_failure)?;
        Ok(RetentionPass {
            due,
            next: next.map(|seconds| Duration::from_secs(u64::try_from(seconds).unwrap_or(0))),
        })
    }
}

fn snapshot_of(row: &sqlx::postgres::PgRow) -> Result<RetentionSnapshot, VaultError> {
    let count = |column: &str| -> Result<u64, VaultError> {
        let value: i64 = row.try_get(column).map_err(storage_failure)?;
        u64::try_from(value).map_err(|_| VaultError::StorageFailed)
    };
    let pins: Vec<String> = row.try_get("pins").map_err(storage_failure)?;
    let active_pins: BTreeSet<_> = pins
        .iter()
        .map(|source| match source.as_str() {
            "operator" => Ok(PinSource::Operator),
            "user" => Ok(PinSource::User),
            "replaced_history" => Ok(PinSource::ReplacedHistory),
            _ => Err(VaultError::StorageFailed),
        })
        .collect::<Result<_, _>>()?;
    let deadline: Option<i64> = row.try_get("deadline").map_err(storage_failure)?;
    Ok(RetentionSnapshot {
        snapshot_id: row.try_get("snapshot_id").map_err(storage_failure)?,
        mirror_id: row.try_get("mirror_id").map_err(storage_failure)?,
        created_at_epoch_seconds: count("created_at")?,
        restorable: row.try_get("restorable").map_err(storage_failure)?,
        verified: row.try_get("verified").map_err(storage_failure)?,
        last_copy: row.try_get("last_copy").map_err(storage_failure)?,
        active_pins,
        target_inactive: false,
        deletion_not_before_epoch_seconds: deadline
            .map(|value| u64::try_from(value).map_err(|_| VaultError::StorageFailed))
            .transpose()?,
        estimated_bytes: count("bytes")?,
    })
}
