//! Who hears of a failing backup, and how often.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "assertions in a test binary"
)]

use std::time::Duration;

use ratatoskr_vault_core::delivery::{
    Cadence, RepositoryFacts, RepositorySource, ValidatedDelivery,
};
use ratatoskr_vault_core::error::FailureClass;
use ratatoskr_vault_persistence::test_support::TestDatabase;
use ratatoskr_vault_persistence::{WorkEnd, WorkTask};
use uuid::Uuid;

const USER: Uuid = Uuid::from_u128(0x018f_0000_0000_7000_8000_0000_0000_00d1);
const OTHER: Uuid = Uuid::from_u128(0x018f_0000_0000_7000_8000_0000_0000_00d2);
const DONE: WorkEnd = WorkEnd::Succeeded {
    next: Duration::from_hours(24),
};

struct Bench(TestDatabase);

impl Bench {
    async fn new() -> Self {
        Self(TestDatabase::create().await.expect("a database"))
    }

    async fn deliver(&self, name: &str, revision: u64, level: &str, users: &[Uuid]) -> Uuid {
        let policy = ValidatedDelivery {
            preservation_level: level.to_owned(),
            pinned: Some(false),
            include_wiki: Some(false),
            include_releases: Some(false),
            include_issues: Some(false),
            correlation_id: format!("policy:{revision}"),
            policy_revision: Some(revision),
            repository: RepositoryFacts {
                source: Some(RepositorySource {
                    owner: "po4yka".to_owned(),
                    name: name.to_owned(),
                }),
                cadence: Cadence::Daily,
                size_hint_bytes: None,
                user_ids: users.to_vec(),
            },
        };
        let database = &self.0.database;
        let target = database
            .ingest_delivery("github", name, "test", Uuid::now_v7(), &policy)
            .await
            .expect("the delivery is stored");
        database
            .ensure_target_work(target, false)
            .await
            .expect("the work is planned");
        target
    }

    /// Runs one task of one target now and ends it like this.
    async fn end(&self, target: Uuid, task: WorkTask, end: WorkEnd) {
        sqlx::query(
            "update git_vault.target_work
             set due_at = case when target_id = $1 and task = $2 then now() - interval '1 day'
                               else now() + interval '1 day' end",
        )
        .bind(target)
        .bind(task.as_str())
        .execute(self.0.pool())
        .await
        .expect("only this task is due");
        let work = self
            .0
            .database
            .claim_work(Uuid::now_v7(), Duration::from_mins(1), &[task])
            .await
            .expect("the claim runs")
            .expect("the task is due");
        assert_eq!(work.target_id, target);
        self.0
            .database
            .finish_work(&work, end)
            .await
            .expect("the end is stored");
    }

    async fn fail(&self, target: Uuid, class: FailureClass) {
        self.end(target, WorkTask::Mirror, WorkEnd::Failed(class))
            .await;
    }

    /// The recipient and the title of every queued notification, oldest first.
    async fn raised(&self) -> Vec<(String, String)> {
        sqlx::query_as(
            "select payload->'payload'->>'recipient', payload->'payload'->>'title'
             from git_vault.outbox
             where subject = 'evt.platform.notification.raised.v1' order by position",
        )
        .fetch_all(self.0.pool())
        .await
        .expect("the outbox")
    }

    async fn count(&self) -> usize {
        self.raised().await.len()
    }
}

#[tokio::test]
async fn a_failing_target_raises_once_until_it_succeeds() {
    let bench = Bench::new().await;
    let target = bench.deliver("a", 1, "git_mirror", &[USER]).await;
    bench
        .fail(target, FailureClass::RepositoryUnavailable)
        .await;
    let (recipient, title) = bench.raised().await.remove(0);
    assert_eq!(recipient, format!("user:{USER}"));
    assert!(title.contains("po4yka/a"), "{title}");

    bench
        .fail(target, FailureClass::RepositoryUnavailable)
        .await;
    bench.fail(target, FailureClass::MirrorCorruption).await;
    assert_eq!(bench.count().await, 1, "the target has not succeeded since");
    bench.end(target, WorkTask::Mirror, DONE).await;
    bench
        .fail(target, FailureClass::RepositoryUnavailable)
        .await;
    assert_eq!(bench.count().await, 2, "it began to fail again");
}

#[tokio::test]
async fn a_cause_of_many_targets_raises_once_for_each_user() {
    let bench = Bench::new().await;
    let mut targets = Vec::new();
    for number in 0..8 {
        let users: &[Uuid] = if number == 7 { &[USER, OTHER] } else { &[USER] };
        let name = format!("r-{number}");
        targets.push(bench.deliver(&name, 1, "git_mirror", users).await);
    }
    for target in &targets {
        bench.fail(*target, FailureClass::DiskFull).await;
    }
    let raised = bench.raised().await;
    assert_eq!(raised.len(), 2, "{raised:?}");
    assert_eq!(raised[0].0, format!("user:{USER}"));
    assert_eq!(raised[1].0, format!("user:{OTHER}"));
    assert_eq!(raised[0].1, raised[1].1);
    assert!(!raised[0].1.contains("po4yka"), "{raised:?}");

    // The cause is over when the last target has recovered from it.
    bench.end(targets[0], WorkTask::Mirror, DONE).await;
    bench.fail(targets[0], FailureClass::DiskFull).await;
    assert_eq!(bench.count().await, 2);
    for target in &targets {
        bench.end(*target, WorkTask::Mirror, DONE).await;
    }
    bench.fail(targets[0], FailureClass::DiskFull).await;
    assert_eq!(bench.count().await, 3);
}

/// Whatever stops the work of many repositories at once is one notification, and the next one comes
/// only after it was gone.
#[tokio::test]
async fn each_shared_cause_tells_fifty_targets_once() {
    let bench = Bench::new().await;
    let mut targets = Vec::new();
    for number in 0..50 {
        let name = format!("r-{number}");
        targets.push(bench.deliver(&name, 1, "git_mirror", &[USER]).await);
    }
    // Only a target with a snapshot has something to copy or to delete.
    sqlx::raw_sql(
        "insert into git_vault.mirrors
             (mirror_id, target_id, status, storage_path, created_at, updated_at)
         select target_id, target_id, 'ready', 'mirrors/ab/' || target_id || '.git', now(), now()
         from git_vault.targets;
         insert into git_vault.mirror_lifecycle_runs (run_id, target_id, operation, outcome, created_at)
         select target_id, target_id, 'fetch', 'succeeded', now() from git_vault.targets;
         insert into git_vault.snapshots
             (snapshot_id, target_id, mirror_id, mirror_lifecycle_run_id, format, status, refs_hash,
              created_at)
         select target_id, target_id, target_id, target_id, 'git_bundle', 'built',
                decode(repeat('07', 32), 'hex'), now()
         from git_vault.targets;",
    )
    .execute(bench.0.pool())
    .await
    .expect("the snapshots");
    let mut told = 0;
    for (task, class) in [
        (WorkTask::Mirror, FailureClass::QuotaExceeded),
        (WorkTask::Mirror, FailureClass::DiskFull),
        (WorkTask::Mirror, FailureClass::AuthRequired),
        (WorkTask::Mirror, FailureClass::RateLimited),
        (WorkTask::Copy, FailureClass::RemoteUnavailable),
        (WorkTask::Retention, FailureClass::RemoteUnavailable),
    ] {
        for _failure in 0..class.failures_before_alarm() {
            for target in &targets {
                bench.end(*target, task, WorkEnd::Failed(class)).await;
            }
        }
        told += 1;
        let raised = bench.raised().await;
        assert_eq!(raised.len(), told, "{class:?}: {raised:?}");
        if task != WorkTask::Mirror {
            assert!(raised[told - 1].1.contains("S3"), "{raised:?}");
        }
        for target in &targets {
            bench.end(*target, task, DONE).await;
        }
    }
}

#[tokio::test]
async fn a_failure_that_may_pass_raises_only_after_the_third_time() {
    let bench = Bench::new().await;
    let target = bench.deliver("a", 1, "git_mirror", &[USER]).await;
    for expected in [0, 0, 1, 1] {
        bench.fail(target, FailureClass::RemoteUnavailable).await;
        assert_eq!(bench.count().await, expected);
    }
    // Damage is news also while the host does not answer.
    bench.fail(target, FailureClass::MirrorCorruption).await;
    assert_eq!(bench.count().await, 2);
}

#[tokio::test]
async fn many_targets_with_one_reason_of_their_own_do_not_flood_the_user() {
    let bench = Bench::new().await;
    for number in 0..40 {
        let name = format!("gone-{number}");
        let target = bench.deliver(&name, 1, "git_mirror", &[USER]).await;
        bench
            .fail(target, FailureClass::RepositoryUnavailable)
            .await;
    }
    assert_eq!(bench.count().await, 6, "five by name and one for the rest");
}

#[tokio::test]
async fn nobody_hears_of_a_target_that_is_not_theirs_or_that_the_policy_ended() {
    let bench = Bench::new().await;
    let hidden = bench.deliver("hidden", 1, "git_mirror", &[]).await;
    bench.fail(hidden, FailureClass::DiskFull).await;
    assert_eq!(bench.count().await, 0);

    // A user who comes later hears of it at the next failure.
    bench.deliver("hidden", 2, "git_mirror", &[USER]).await;
    bench.fail(hidden, FailureClass::DiskFull).await;
    assert_eq!(bench.count().await, 1);

    // The user leaves: no id stays, and the ended target holds no cause open.
    bench.deliver("hidden", 3, "git_mirror", &[]).await;
    bench.0.database.tidy_alarms().await.expect("the cleanup");
    let ids: i64 = sqlx::query_scalar("select count(*) from git_vault.raised_alarms")
        .fetch_one(bench.0.pool())
        .await
        .expect("the alarms");
    assert_eq!(ids, 0);
}

#[tokio::test]
async fn a_sent_notification_is_forgotten_after_a_week_and_an_acknowledgement_is_not() {
    let bench = Bench::new().await;
    let target = bench.deliver("a", 1, "git_mirror", &[USER]).await;
    bench
        .fail(target, FailureClass::RepositoryUnavailable)
        .await;
    let age = |days: i32| {
        let pool = bench.0.pool().clone();
        async move {
            sqlx::query("update git_vault.outbox set published_at = now() - $1 * interval '1 day'")
                .bind(days)
                .execute(&pool)
                .await
                .expect("the message was sent");
        }
    };
    age(6).await;
    bench.0.database.tidy_alarms().await.expect("the cleanup");
    assert_eq!(bench.count().await, 1);
    age(8).await;
    bench.0.database.tidy_alarms().await.expect("the cleanup");
    assert_eq!(bench.count().await, 0);
}
