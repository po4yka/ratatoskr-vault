//! The verdict about one target, from its stored evidence, inside the transaction that ends a run.

use ratatoskr_vault_core::error::{FailureClass, VaultError};
use ratatoskr_vault_core::health::{Evidence, Verdict, judge};
use ratatoskr_vault_core::target_state::TargetStatus;
use uuid::Uuid;

use crate::classify_status_update_failure;
use crate::moves::settle_target;

/// Judges one target and moves it to the state of the verdict. The caller holds the row lock.
pub(crate) async fn judge_target(
    connection: &mut sqlx::PgConnection,
    target_id: Uuid,
    status: TargetStatus,
) -> Result<(), VaultError> {
    if matches!(
        status,
        TargetStatus::Paused
            | TargetStatus::Excluded
            | TargetStatus::Deleting
            | TargetStatus::Deleted
    ) {
        return Ok(());
    }
    let evidence = evidence(connection, target_id)
        .await
        .map_err(|error| classify_status_update_failure(&error))?;
    let (to, reason) = match judge(&evidence) {
        Verdict::Healthy => (TargetStatus::Healthy, None),
        Verdict::Pending => (TargetStatus::Verifying, None),
        Verdict::Degraded(class) => (TargetStatus::Degraded, Some(class)),
    };
    settle_target(connection, target_id, status, to, reason).await
}

async fn evidence(
    connection: &mut sqlx::PgConnection,
    target_id: Uuid,
) -> Result<Evidence, sqlx::Error> {
    let failures: Vec<(String, String)> = sqlx::query_as(
        "select task, failure_class from git_vault.target_work
         where target_id = $1 and failure_class is not null",
    )
    .bind(target_id)
    .fetch_all(&mut *connection)
    .await?;
    let failure = |task: &str| {
        failures
            .iter()
            .find(|(failed, _class)| failed == task)
            .map(|(_task, class)| class_of(class))
    };
    let (unsupported_collector, wiki_failure) = requirements(connection, target_id).await?;
    let (snapshot_verified, drill_passed, copy_missing): (bool, bool, bool) = sqlx::query_as(
        "with latest as (
                 select snapshot_id from git_vault.snapshots
                 where target_id = $1
                   and status not in ('failed', 'quarantined', 'expired', 'deleted')
                 order by created_at desc, snapshot_id desc limit 1
             )
             select
                 coalesce((select outcome = 'passed' from git_vault.integrity_checks
                           join latest using (snapshot_id)
                           order by finished_at desc, check_id desc limit 1), false),
                 coalesce((select drill.outcome = 'passed' from git_vault.restore_drills drill
                           join git_vault.snapshots using (snapshot_id)
                           where snapshots.target_id = $1
                           order by drill.finished_at desc, drill.drill_id desc limit 1), false),
                 exists (
                     select 1 from git_vault.replica_targets replica
                     cross join latest join git_vault.snapshot_artifacts using (snapshot_id)
                     where replica.enabled and replica.required and not exists (
                         select 1 from git_vault.replica_placements placement
                         where placement.artifact_id = snapshot_artifacts.artifact_id
                           and placement.replica_target_id = replica.replica_target_id
                     )
                 )",
    )
    .bind(target_id)
    .fetch_one(connection)
    .await?;
    Ok(Evidence {
        mirror_failure: failure("mirror"),
        verification_failure: failure("verify"),
        copy_failure: failure("copy"),
        drill_failure: failure("drill"),
        retention_failure: failure("retention"),
        snapshot_verified,
        drill_passed,
        copy_missing,
        unsupported_collector,
        wiki_failure,
    })
}

/// What the governing policy asks for beyond the mirror: data that no collector preserves, and the
/// failure of the last search for a wiki that the policy wants.
async fn requirements(
    connection: &mut sqlx::PgConnection,
    target_id: Uuid,
) -> Result<(bool, Option<FailureClass>), sqlx::Error> {
    let row: Option<(bool, Option<String>)> = sqlx::query_as(
        "select include_releases or include_issues or preservation_level = 'complete_archive',
                case when include_wiki then (
                    select failure_class from git_vault.collector_runs
                    where collector_runs.target_id = $1 and collector = 'wiki'
                    order by ran_at desc, collector_run_id desc limit 1
                ) end
         from git_vault.desired_state_revisions
         where target_id = $1 order by policy_revision desc limit 1",
    )
    .bind(target_id)
    .fetch_optional(connection)
    .await?;
    Ok(row.map_or((false, None), |(unsupported, wiki)| {
        (unsupported, wiki.as_deref().map(class_of))
    }))
}

/// A stored failure is always a failure, also when its word belongs to an older vocabulary.
fn class_of(code: &str) -> FailureClass {
    FailureClass::from_code(code).unwrap_or(FailureClass::DependencyUnavailable)
}
