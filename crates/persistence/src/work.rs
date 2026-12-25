//! The work of every target, read from the database: claims, leases, results and backoff.

use std::time::Duration;

use ratatoskr_vault_core::error::{FailureClass, VaultError};
use ratatoskr_vault_core::target_state::TargetStatus;
use uuid::Uuid;

use crate::health::judge_target;
use crate::moves::{locked_status, move_target};
use crate::{Database, classify_status_update_failure};

/// The advisory lock that lets one claim run at a time, so two workers cannot both find a target
/// without a live lease.
const CLAIM_LOCK: i64 = 0x7261_7461_7661_7505;

/// One kind of work for one target. Each kind has its own time and its own backoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkTask {
    /// Clone or fetch, then a snapshot of what changed and its first check.
    Mirror,
    /// The check of stored snapshots.
    Verify,
    /// The copy to the replica targets.
    Copy,
    /// The restore drill.
    Drill,
    /// The deletion of snapshots that the retention rules release.
    Retention,
}

impl WorkTask {
    /// Every task, in the order in which a new target needs them.
    pub const ALL: [Self; 5] = [
        Self::Mirror,
        Self::Verify,
        Self::Copy,
        Self::Drill,
        Self::Retention,
    ];

    /// The stored word.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mirror => "mirror",
            Self::Verify => "verify",
            Self::Copy => "copy",
            Self::Drill => "drill",
            Self::Retention => "retention",
        }
    }

    fn from_word(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|task| task.as_str() == word)
    }
}

/// One task that this process holds the lease of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimedWork {
    /// The target to work on.
    pub target_id: Uuid,
    /// What to do.
    pub task: WorkTask,
    /// The holder of the lease.
    pub lease_owner: Uuid,
    /// Failures in a row before this run.
    pub consecutive_failures: u32,
    /// The policy revision that the run acts on.
    pub policy_revision: i64,
}

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkEnd {
    /// The task is done until the time passed.
    Succeeded {
        /// The time to the next run.
        next: Duration,
    },
    /// The task failed. The next run follows from the class and the number of failures.
    Failed(FailureClass),
    /// Nothing failed, and the task is not done either: more is left, or there was no room.
    Later {
        /// The time to the next run.
        next: Duration,
    },
}

type ClaimRow = (Uuid, String, i32, i64);

impl Database {
    /// Makes sure that every task of a target is planned, and plans it for now when the policy
    /// changed something that the tasks act on.
    ///
    /// `restart` plans everything for now whatever the policy says, for a target that came back.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the rows cannot be written.
    pub async fn ensure_target_work(
        &self,
        target_id: Uuid,
        restart: bool,
    ) -> Result<(), VaultError> {
        let mut tx = self.pool().begin().await.map_err(storage)?;
        ensure_work(&mut tx, target_id, restart).await?;
        tx.commit().await.map_err(storage)
    }

    /// Takes the task that has waited longest, or nothing when no task is due.
    ///
    /// A target has at most one live lease over all its tasks. The other tasks wait for the first
    /// snapshot. `tasks` names what the caller has room for.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the claim cannot commit.
    pub async fn claim_work(
        &self,
        lease_owner: Uuid,
        lease: Duration,
        tasks: &[WorkTask],
    ) -> Result<Option<ClaimedWork>, VaultError> {
        let mut tx = self.pool().begin().await.map_err(storage)?;
        sqlx::query("select pg_advisory_xact_lock($1)")
            .bind(CLAIM_LOCK)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        let row: Option<ClaimRow> = sqlx::query_as(
            "with due as (
                 select work.target_id, work.task
                 from git_vault.target_work work
                 join git_vault.targets using (target_id)
                 where work.due_at <= now() and work.lease_owner is null
                   and targets.status not in ('paused', 'excluded', 'deleting', 'deleted')
                   and work.task = any ($3::text[])
                   and (work.task = 'mirror' or exists (
                       select 1 from git_vault.snapshots
                       where snapshots.target_id = work.target_id
                         and snapshots.status not in ('failed', 'quarantined', 'expired', 'deleted')
                   ))
                   and not exists (
                       select 1 from git_vault.target_work other
                       where other.target_id = work.target_id and other.lease_owner is not null
                   )
                 order by work.due_at,
                          array_position(array['mirror', 'verify', 'copy', 'drill', 'retention'],
                                         work.task),
                          work.target_id
                 limit 1
                 for update of work skip locked
             )
             update git_vault.target_work work
             set lease_owner = $1, last_started_at = now(),
                 lease_expires_at = now() + $2 * interval '1 millisecond'
             from due
             where work.target_id = due.target_id and work.task = due.task
             returning work.target_id, work.task, work.consecutive_failures, work.policy_revision",
        )
        .bind(lease_owner)
        .bind(millis(lease))
        .bind(tasks.iter().map(|task| task.as_str()).collect::<Vec<_>>())
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage)?;
        tx.commit().await.map_err(storage)?;
        row.map(|(target_id, task, failures, policy_revision)| {
            Ok(ClaimedWork {
                target_id,
                task: WorkTask::from_word(&task).ok_or(VaultError::StorageFailed)?,
                lease_owner,
                consecutive_failures: u32::try_from(failures).unwrap_or(0),
                policy_revision,
            })
        })
        .transpose()
    }

    /// Prolongs the lease. False means that the lease is lost and the run must stop.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the update cannot run.
    pub async fn renew_work(
        &self,
        work: &ClaimedWork,
        lease: Duration,
    ) -> Result<bool, VaultError> {
        sqlx::query(
            "update git_vault.target_work
             set lease_expires_at = now() + $4 * interval '1 millisecond'
             where target_id = $1 and task = $2 and lease_owner = $3",
        )
        .bind(work.target_id)
        .bind(work.task.as_str())
        .bind(work.lease_owner)
        .bind(millis(lease))
        .execute(self.pool())
        .await
        .map(|done| done.rows_affected() == 1)
        .map_err(storage)
    }

    /// Ends a run: the result, the next time, the state of the target and its event commit
    /// together. A lost lease changes nothing.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the transaction cannot commit.
    pub async fn finish_work(&self, work: &ClaimedWork, end: WorkEnd) -> Result<(), VaultError> {
        let mut tx = self.pool().begin().await.map_err(storage)?;
        let status = locked_status(&mut tx, work.target_id).await?;
        if end_run(&mut tx, work, end).await?
            && let Some(status) = status
        {
            // The database may have been away when a part of the run wanted to store its end.
            forget_unfinished(&mut tx, work.target_id).await?;
            self.settle_alarm(&mut tx, work, status, end).await?;
            judge_target(&mut tx, work.target_id, status).await?;
        }
        tx.commit().await.map_err(storage)
    }

    /// Gives a task back that this process stops before its end. That is no failure: the task is
    /// due at once.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the transaction cannot commit.
    pub async fn hand_back_work(&self, work: &ClaimedWork) -> Result<(), VaultError> {
        let mut tx = self.pool().begin().await.map_err(storage)?;
        let status = locked_status(&mut tx, work.target_id).await?;
        let next = Duration::ZERO;
        if end_run(&mut tx, work, WorkEnd::Later { next }).await? {
            forget_unfinished(&mut tx, work.target_id).await?;
            let unfinished = matches!(
                status,
                Some(
                    TargetStatus::Cloning
                        | TargetStatus::Fetching
                        | TargetStatus::Snapshotting
                        | TargetStatus::Verifying
                )
            );
            if unfinished && work.task == WorkTask::Mirror {
                let reason = Some(FailureClass::Interrupted);
                move_target(
                    &mut tx,
                    work.target_id,
                    status,
                    TargetStatus::Degraded,
                    reason,
                )
                .await?;
            }
        }
        tx.commit().await.map_err(storage)
    }

    /// Ends every run whose lease expired, as a failure of the process that held it.
    ///
    /// Returns how many there were.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when a transaction cannot commit.
    pub async fn recover_expired_work(&self) -> Result<usize, VaultError> {
        let expired: Vec<(Uuid, String, i32, i64, Uuid)> = sqlx::query_as(
            "select target_id, task, consecutive_failures, policy_revision, lease_owner
             from git_vault.target_work where lease_expires_at <= now()
             order by lease_expires_at",
        )
        .fetch_all(self.pool())
        .await
        .map_err(storage)?;
        for (target_id, task, failures, policy_revision, lease_owner) in &expired {
            let work = ClaimedWork {
                target_id: *target_id,
                task: WorkTask::from_word(task).ok_or(VaultError::StorageFailed)?,
                lease_owner: *lease_owner,
                consecutive_failures: u32::try_from(*failures).unwrap_or(0),
                policy_revision: *policy_revision,
            };
            let mut tx = self.pool().begin().await.map_err(storage)?;
            let status = locked_status(&mut tx, work.target_id).await?;
            let end = WorkEnd::Failed(FailureClass::Interrupted);
            if end_run(&mut tx, &work, end).await?
                && let Some(status) = status
            {
                forget_unfinished(&mut tx, work.target_id).await?;
                self.settle_alarm(&mut tx, &work, status, end).await?;
                judge_target(&mut tx, work.target_id, status).await?;
            }
            tx.commit().await.map_err(storage)?;
        }
        Ok(expired.len())
    }

    /// Whether another process still holds a lease, so that its files must stay.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the query fails.
    pub async fn other_worker_is_live(&self, lease_owner: Uuid) -> Result<bool, VaultError> {
        sqlx::query_scalar(
            "select exists(select 1 from git_vault.target_work
                           where lease_owner is not null and lease_owner <> $1)",
        )
        .bind(lease_owner)
        .fetch_one(self.pool())
        .await
        .map_err(storage)
    }

    /// Plans one task for now, unless it waits after a failure of its own.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the update cannot run.
    pub async fn bring_forward(&self, target_id: Uuid, task: WorkTask) -> Result<(), VaultError> {
        sqlx::query(
            "update git_vault.target_work set due_at = now()
             where target_id = $1 and task = $2 and consecutive_failures = 0 and due_at > now()",
        )
        .bind(target_id)
        .bind(task.as_str())
        .execute(self.pool())
        .await
        .map(|_| ())
        .map_err(storage)
    }

    /// Plans for now what a new configuration can change: every copy, and every task that failed
    /// for a reason that a person had to repair. The worker calls this when it starts.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when the update cannot run.
    pub async fn retry_after_restart(&self) -> Result<(), VaultError> {
        let repairable: Vec<&str> = FailureClass::ALL
            .into_iter()
            .filter(|class| {
                class.group() == ratatoskr_vault_core::error::FailureGroup::ActionRequired
            })
            .map(FailureClass::code)
            .collect();
        sqlx::query(
            "update git_vault.target_work set due_at = now()
             where due_at > now() and lease_owner is null
               and ((task = 'copy' and consecutive_failures = 0) or failure_class = any($1))",
        )
        .bind(repairable)
        .execute(self.pool())
        .await
        .map(|_| ())
        .map_err(storage)
    }
}

/// The body of [`Database::ensure_target_work`], for a caller that has a transaction.
pub(crate) async fn ensure_work(
    connection: &mut sqlx::PgConnection,
    target_id: Uuid,
    restart: bool,
) -> Result<(), VaultError> {
    sqlx::query(
        "with governing as (
             select * from git_vault.desired_state_revisions
             where target_id = $1 order by policy_revision desc limit 1
         )
         insert into git_vault.target_work as work (target_id, task, due_at, policy_revision)
         select $1, task, now(), governing.policy_revision
         from governing cross join unnest($2::text[]) as task
         on conflict (target_id, task) do update
             set due_at = now(), policy_revision = excluded.policy_revision,
                 consecutive_failures = 0, failure_class = null, failing_since = null,
                 alarm = case when $3 then null else work.alarm end
             where $3 or exists (
                 select 1 from git_vault.desired_state_revisions known, governing
                 where known.target_id = $1 and known.policy_revision = work.policy_revision
                   and (known.preservation_level, known.include_wiki,
                        known.repository_owner, known.repository_name, known.mirror_cadence)
                       is distinct from
                       (governing.preservation_level, governing.include_wiki,
                        governing.repository_owner, governing.repository_name,
                        governing.mirror_cadence)
             )",
    )
    .bind(target_id)
    .bind(WorkTask::ALL.map(WorkTask::as_str).to_vec())
    .bind(restart)
    .execute(connection)
    .await
    .map(|_| ())
    .map_err(storage)
}

/// Writes the result of a run and frees the lease. False when the lease was lost.
///
/// A policy that changed during the run makes the task due at once.
async fn end_run(
    connection: &mut sqlx::PgConnection,
    work: &ClaimedWork,
    end: WorkEnd,
) -> Result<bool, VaultError> {
    let (next, failure, succeeded) = match end {
        WorkEnd::Succeeded { next } => (next, None, true),
        WorkEnd::Later { next } => (next, None, false),
        WorkEnd::Failed(class) => (
            class.retry_delay(work.consecutive_failures.saturating_add(1)),
            Some(class.code()),
            false,
        ),
    };
    sqlx::query(
        "update git_vault.target_work
         set lease_owner = null, lease_expires_at = null,
             due_at = case when policy_revision > $4 then now()
                           else now() + $5 * interval '1 millisecond' end,
             consecutive_failures = case when $7 then 0
                 when $6::text is null then consecutive_failures
                 else consecutive_failures + 1 end,
             failure_class = case when $7 then null else coalesce($6, failure_class) end,
             failing_since = case when $7 then null
                 when $6::text is null then failing_since
                 else coalesce(failing_since, now()) end,
             last_succeeded_at = case when $7 then now() else last_succeeded_at end
         where target_id = $1 and task = $2 and lease_owner = $3",
    )
    .bind(work.target_id)
    .bind(work.task.as_str())
    .bind(work.lease_owner)
    .bind(work.policy_revision)
    .bind(millis(next))
    .bind(failure)
    .bind(succeeded)
    .execute(connection)
    .await
    .map(|done| done.rows_affected() == 1)
    .map_err(storage)
}

/// Frees what an unfinished run still holds: reserved bytes and running copies.
async fn forget_unfinished(
    connection: &mut sqlx::PgConnection,
    target_id: Uuid,
) -> Result<(), VaultError> {
    sqlx::query("delete from git_vault.mirror_quota_reservations where target_id = $1")
        .bind(target_id)
        .execute(&mut *connection)
        .await
        .map_err(storage)?;
    sqlx::query(
        "update git_vault.replication_attempts attempts
         set outcome = 'abandoned', failure_class = 'lease_expired', finished_at = now()
         from git_vault.snapshot_artifacts artifacts
         join git_vault.snapshots using (snapshot_id)
         where attempts.artifact_id = artifacts.artifact_id and attempts.outcome = 'running'
           and snapshots.target_id = $1",
    )
    .bind(target_id)
    .execute(connection)
    .await
    .map(|_| ())
    .map_err(storage)
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "map_err owns the database diagnostic before replacing it with the public taxonomy"
)]
fn storage(error: sqlx::Error) -> VaultError {
    classify_status_update_failure(&error)
}
