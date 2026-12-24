//! The stored work of the targets: who may do what, what a failure costs, and what a dead process
//! leaves behind.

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
use ratatoskr_vault_core::target_state::TargetStatus;
use ratatoskr_vault_persistence::test_support::TestDatabase;
use ratatoskr_vault_persistence::{ClaimedWork, QuotaReservationOutcome, WorkEnd, WorkTask};
use uuid::Uuid;

/// Where a move came from, where it went, why, and the policy revision.
type Move = (Option<String>, String, Option<String>, Option<i64>);

const LEASE: Duration = Duration::from_mins(1);

fn policy(revision: u64, name: &str) -> ValidatedDelivery {
    ValidatedDelivery {
        preservation_level: "git_mirror".to_owned(),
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
            size_hint_bytes: Some(4096),
            user_ids: Vec::new(),
        },
    }
}

async fn deliver(fixture: &TestDatabase, repository: &str, policy: &ValidatedDelivery) -> Uuid {
    let target_id = fixture
        .database
        .ingest_delivery("github", repository, "test", Uuid::now_v7(), policy)
        .await
        .expect("the delivery is stored");
    fixture
        .database
        .ensure_target_work(target_id, false)
        .await
        .expect("the work is planned");
    target_id
}

async fn claim(fixture: &TestDatabase, owner: Uuid) -> Option<ClaimedWork> {
    fixture
        .database
        .claim_work(owner, LEASE, &WorkTask::ALL)
        .await
        .expect("the claim runs")
}

/// The stored due time in seconds from now, the failures in a row and the failure class.
async fn planned(fixture: &TestDatabase, target: Uuid, task: &str) -> (i64, i32, Option<String>) {
    sqlx::query_as(
        "select extract(epoch from due_at - now())::bigint, consecutive_failures, failure_class
         from git_vault.target_work where target_id = $1 and task = $2",
    )
    .bind(target)
    .bind(task)
    .fetch_one(fixture.pool())
    .await
    .expect("the work row")
}

async fn state(fixture: &TestDatabase, target: Uuid) -> (String, Option<String>) {
    sqlx::query_as("select status, degraded_reason from git_vault.targets where target_id = $1")
        .bind(target)
        .fetch_one(fixture.pool())
        .await
        .expect("the target row")
}

#[tokio::test]
async fn a_failure_delays_its_own_target_and_leaves_an_event_with_the_reason() {
    let fixture = TestDatabase::create().await.expect("a database");
    let owner = Uuid::now_v7();
    let failing = deliver(&fixture, "repository:a", &policy(1, "a")).await;
    let other = deliver(&fixture, "repository:b", &policy(1, "b")).await;

    let first = claim(&fixture, owner).await.expect("work is due");
    let second = claim(&fixture, owner).await.expect("work is due");
    assert_eq!((first.target_id, first.task), (failing, WorkTask::Mirror));
    assert_eq!((second.target_id, second.task), (other, WorkTask::Mirror));
    assert_eq!(
        claim(&fixture, owner).await,
        None,
        "checks, copies and drills wait for the first snapshot"
    );

    let failed = WorkEnd::Failed(FailureClass::RemoteUnavailable);
    fixture
        .database
        .finish_work(&first, failed)
        .await
        .expect("the failure is stored");
    let (due, failures, class) = planned(&fixture, failing, "mirror").await;
    assert!((50..=60).contains(&due), "due in {due}s");
    assert_eq!(failures, 1);
    assert_eq!(class.as_deref(), Some("vault.remote.unavailable"));
    assert_eq!(
        state(&fixture, failing).await,
        (
            "degraded".to_owned(),
            Some("vault.remote.unavailable".to_owned())
        )
    );
    let reasons: Vec<Move> = sqlx::query_as(
        "select payload->>'from_status', payload->>'to_status', payload->>'degraded_reason',
                (payload->>'policy_revision')::bigint
         from git_vault.events where aggregate_id = $1 order by recorded_at, event_id",
    )
    .bind(failing.to_string())
    .fetch_all(fixture.pool())
    .await
    .expect("the events");
    assert_eq!(
        reasons,
        [
            (None, "requested".to_owned(), None, Some(1)),
            (
                Some("requested".to_owned()),
                "degraded".to_owned(),
                Some("vault.remote.unavailable".to_owned()),
                Some(1)
            ),
        ]
    );
    assert_eq!(state(&fixture, other).await.0, "requested");
    fixture.cleanup().await.expect("cleanup");
}

#[tokio::test]
async fn only_a_policy_that_changes_the_work_plans_it_again() {
    let fixture = TestDatabase::create().await.expect("a database");
    let owner = Uuid::now_v7();
    let target = deliver(&fixture, "repository:a", &policy(1, "a")).await;
    let done = WorkEnd::Succeeded {
        next: Duration::from_hours(24),
    };
    let work = claim(&fixture, owner).await.expect("work is due");
    fixture
        .database
        .finish_work(&work, done)
        .await
        .expect("end");

    deliver(&fixture, "repository:a", &policy(2, "a")).await;
    assert!(planned(&fixture, target, "mirror").await.0 > 80_000);

    deliver(&fixture, "repository:a", &policy(3, "renamed")).await;
    let work = claim(&fixture, owner).await.expect("the rename is work");
    assert_eq!(work.policy_revision, 3);

    // The policy changes again while the run is on its way.
    deliver(&fixture, "repository:a", &policy(4, "again")).await;
    fixture
        .database
        .finish_work(&work, done)
        .await
        .expect("end");
    let again = claim(&fixture, owner).await.expect("due at once");
    assert_eq!((again.task, again.policy_revision), (WorkTask::Mirror, 4));
    fixture.cleanup().await.expect("cleanup");
}

#[tokio::test]
async fn work_of_a_dead_process_comes_back_as_a_failure_and_frees_its_bytes() {
    let fixture = TestDatabase::create().await.expect("a database");
    let (dead, alive) = (Uuid::now_v7(), Uuid::now_v7());
    let target = deliver(&fixture, "repository:a", &policy(1, "a")).await;
    let work = claim(&fixture, dead).await.expect("work is due");
    let database = &fixture.database;
    database
        .set_target_status(target, TargetStatus::Cloning, None)
        .await
        .expect("cloning");
    let reserved = database
        .reserve_mirror_quota(target, Uuid::now_v7(), 100, 100, 100)
        .await
        .expect("reserve");
    assert_eq!(reserved, QuotaReservationOutcome::Reserved);
    assert_eq!(database.recover_expired_work().await.expect("recover"), 0);
    assert!(database.other_worker_is_live(alive).await.expect("read"));

    assert!(
        database
            .renew_work(&work, Duration::ZERO)
            .await
            .expect("renew")
    );
    assert_eq!(database.recover_expired_work().await.expect("recover"), 1);

    assert_eq!(
        state(&fixture, target).await,
        (
            "degraded".to_owned(),
            Some("vault.operation.interrupted".to_owned())
        )
    );
    assert_eq!(planned(&fixture, target, "mirror").await.1, 1);
    let again = database
        .reserve_mirror_quota(target, Uuid::now_v7(), 100, 100, 100)
        .await
        .expect("reserve");
    assert_eq!(again, QuotaReservationOutcome::Reserved);

    // The process was only slow. Its lease is gone, so its result changes nothing.
    assert!(!database.renew_work(&work, LEASE).await.expect("renew"));
    let done = WorkEnd::Succeeded { next: LEASE };
    database.finish_work(&work, done).await.expect("ignored");
    assert_eq!(planned(&fixture, target, "mirror").await.1, 1);
    fixture.cleanup().await.expect("cleanup");
}

#[tokio::test]
async fn a_handed_back_task_is_due_at_once_and_counts_no_failure() {
    let fixture = TestDatabase::create().await.expect("a database");
    let target = deliver(&fixture, "repository:a", &policy(1, "a")).await;
    let work = claim(&fixture, Uuid::now_v7()).await.expect("work is due");
    let database = &fixture.database;
    database
        .set_target_status(target, TargetStatus::Cloning, None)
        .await
        .expect("cloning");

    database.hand_back_work(&work).await.expect("hand back");

    assert_eq!(state(&fixture, target).await.0, "degraded");
    let next = claim(&fixture, Uuid::now_v7()).await.expect("due at once");
    assert_eq!(next.consecutive_failures, 0);
    fixture.cleanup().await.expect("cleanup");
}

#[tokio::test]
async fn an_excluded_target_has_no_work() {
    let fixture = TestDatabase::create().await.expect("a database");
    let target = deliver(&fixture, "repository:a", &policy(1, "a")).await;
    let mut withdrawal = policy(2, "a");
    withdrawal.preservation_level = "none".to_owned();
    fixture
        .database
        .apply_transition(target, TargetStatus::Excluded, &withdrawal)
        .await
        .expect("excluded");

    assert_eq!(claim(&fixture, Uuid::now_v7()).await, None);
    fixture.cleanup().await.expect("cleanup");
}
