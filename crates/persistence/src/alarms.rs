//! Who hears of a failing backup: one notification for each user and subject until it is over.
//!
//! `target_work.alarm` says which subject a failing task belongs to. A row in `raised_alarms` says
//! that a user heard of a subject. The subject is over for the user when no task of a target of
//! this user has it any more.

use ratatoskr_service_runtime::OutboxMessage;
use ratatoskr_vault_core::alarm::{
    AlarmSubject, EventEnvelope, NAMED_TARGETS, NOTIFICATION_SUBJECT, NotificationError,
    notification,
};
use ratatoskr_vault_core::error::{FailureClass, VaultError};
use ratatoskr_vault_core::target_state::TargetStatus;
use uuid::Uuid;

use crate::work::{ClaimedWork, WorkEnd, WorkTask};
use crate::{Database, classify_status_update_failure};

/// The advisory lock around the alarms. Two targets that fail together may have one cause.
const ALARM_LOCK: i64 = 0x7261_7461_7661_7506;

impl Database {
    /// Forgets the alarms that are over and the notifications that were sent a week ago.
    ///
    /// Both hold the id of a user.
    ///
    /// # Errors
    ///
    /// [`VaultError::StorageFailed`] when a statement fails.
    pub async fn tidy_alarms(&self) -> Result<(), VaultError> {
        let mut tx = self.pool().begin().await.map_err(storage)?;
        lock(&mut tx).await?;
        close_alarms(&mut tx).await?;
        sqlx::query(
            "delete from git_vault.outbox
             where subject = $1 and published_at < now() - interval '7 days'",
        )
        .bind(NOTIFICATION_SUBJECT)
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
        tx.commit().await.map_err(storage)
    }

    /// Queues one notification. The result of the work matters more than the news about it, so one
    /// that cannot be built is only logged.
    pub(crate) async fn tell(
        &self,
        connection: &mut sqlx::PgConnection,
        event: Result<EventEnvelope, NotificationError>,
    ) -> Result<(), VaultError> {
        let message = event
            .map_err(|error| error.to_string())
            .and_then(|event| OutboxMessage::event(&event).map_err(|error| error.to_string()));
        match message {
            Ok(message) => {
                self.outbox()
                    .enqueue(connection, &message)
                    .await
                    .map_err(storage)?;
            }
            Err(error) => tracing::error!(%error, "a notification could not be built"),
        }
        Ok(())
    }

    /// Brings the alarms in line with the end of a run, in the transaction that stores the end.
    pub(crate) async fn settle_alarm(
        &self,
        connection: &mut sqlx::PgConnection,
        work: &ClaimedWork,
        status: TargetStatus,
        end: WorkEnd,
    ) -> Result<(), VaultError> {
        let known: Option<String> = sqlx::query_scalar(
            "select alarm from git_vault.target_work where target_id = $1 and task = $2",
        )
        .bind(work.target_id)
        .bind(work.task.as_str())
        .fetch_one(&mut *connection)
        .await
        .map_err(storage)?;
        match end {
            WorkEnd::Later { .. } => Ok(()),
            WorkEnd::Succeeded { .. } if known.is_none() => Ok(()),
            WorkEnd::Succeeded { .. } => {
                lock(connection).await?;
                set_alarm(connection, work, None).await?;
                close_alarms(connection).await
            }
            WorkEnd::Failed(class) => {
                let failures = work.consecutive_failures.saturating_add(1);
                let quiet = known.is_none() && failures < class.failures_before_alarm();
                if quiet || !status.is_active() {
                    return Ok(());
                }
                lock(connection).await?;
                self.raise(connection, work, class, known).await
            }
        }
    }

    async fn raise(
        &self,
        connection: &mut sqlx::PgConnection,
        work: &ClaimedWork,
        class: FailureClass,
        known: Option<String>,
    ) -> Result<(), VaultError> {
        let subject = subject(connection, work, class).await?;
        let key = subject.key();
        // A target that a user heard of stays one subject until it succeeds. A shared cause gives
        // way to anything that no retry repairs.
        let keeps = known.as_deref().is_some_and(|known| {
            !known.starts_with("cause:") || (class.failures_before_alarm() > 1 && known != key)
        });
        if !keeps {
            set_alarm(connection, work, Some(&key)).await?;
        }
        close_alarms(connection).await?;
        let stored = if keeps { known.unwrap_or(key) } else { key };
        let users: Vec<Uuid> = sqlx::query_scalar(
            "insert into git_vault.raised_alarms (user_id, subject, raised_at)
             select user_id, $2, now()
             from git_vault.targets
             join git_vault.target_users
               on target_users.target_id = coalesce(targets.parent_target_id, targets.target_id)
             where targets.target_id = $1
             on conflict do nothing
             returning user_id",
        )
        .bind(work.target_id)
        .bind(&stored)
        .fetch_all(&mut *connection)
        .await
        .map_err(storage)?;
        if users.is_empty() {
            return Ok(());
        }
        let repository = repository_name(connection, work.target_id).await?;
        for user in users {
            let event = notification(user, subject, class, repository.as_deref());
            self.tell(connection, event).await?;
        }
        Ok(())
    }
}

async fn lock(connection: &mut sqlx::PgConnection) -> Result<(), VaultError> {
    sqlx::query("select pg_advisory_xact_lock($1)")
        .bind(ALARM_LOCK)
        .execute(connection)
        .await
        .map(|_| ())
        .map_err(storage)
}

/// The subject of this failure. When enough targets of the same class were told by name, one
/// subject stands for the rest.
async fn subject(
    connection: &mut sqlx::PgConnection,
    work: &ClaimedWork,
    class: FailureClass,
) -> Result<AlarmSubject, VaultError> {
    let off_host = matches!(
        work.task,
        WorkTask::Copy | WorkTask::Drill | WorkTask::Retention
    );
    let subject = AlarmSubject::of(class, work.target_id, off_host);
    if !matches!(subject, AlarmSubject::Target(_)) {
        return Ok(subject);
    }
    let named: i64 = sqlx::query_scalar(
        "select count(distinct target_id) from git_vault.target_work
         where alarm like 'target:%' and failure_class = $1 and target_id <> $2",
    )
    .bind(class.code())
    .bind(work.target_id)
    .fetch_one(connection)
    .await
    .map_err(storage)?;
    Ok(if named < NAMED_TARGETS {
        subject
    } else {
        AlarmSubject::Many(class)
    })
}

async fn set_alarm(
    connection: &mut sqlx::PgConnection,
    work: &ClaimedWork,
    alarm: Option<&str>,
) -> Result<(), VaultError> {
    sqlx::query("update git_vault.target_work set alarm = $3 where target_id = $1 and task = $2")
        .bind(work.target_id)
        .bind(work.task.as_str())
        .bind(alarm)
        .execute(connection)
        .await
        .map(|_| ())
        .map_err(storage)
}

/// Removes every alarm that no failing task of a target of its user holds any more.
async fn close_alarms(connection: &mut sqlx::PgConnection) -> Result<(), VaultError> {
    sqlx::query(
        "delete from git_vault.raised_alarms raised
         where not exists (
             select 1 from git_vault.target_work work
             join git_vault.targets using (target_id)
             join git_vault.target_users
               on target_users.target_id = coalesce(targets.parent_target_id, targets.target_id)
             where work.alarm = raised.subject and target_users.user_id = raised.user_id
               and targets.status not in ('paused', 'excluded', 'deleting', 'deleted')
         )",
    )
    .execute(connection)
    .await
    .map(|_| ())
    .map_err(storage)
}

/// `owner/name` of the target, or of the parent of a wiki.
pub(crate) async fn repository_name(
    connection: &mut sqlx::PgConnection,
    target_id: Uuid,
) -> Result<Option<String>, VaultError> {
    sqlx::query_scalar(
        "select repository_owner || '/' || repository_name
                || case when targets.target_kind = 'wiki' then ' (wiki)' else '' end
         from git_vault.targets
         join git_vault.desired_state_revisions revisions
           on revisions.target_id = coalesce(targets.parent_target_id, targets.target_id)
         where targets.target_id = $1
         order by revisions.policy_revision desc limit 1",
    )
    .bind(target_id)
    .fetch_optional(connection)
    .await
    .map(Option::flatten)
    .map_err(storage)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "map_err owns the database diagnostic before replacing it with the public taxonomy"
)]
fn storage(error: sqlx::Error) -> VaultError {
    classify_status_update_failure(&error)
}
