//! The worker deletes old snapshots, and refuses new work on a full disk.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "assertions in a test binary"
)]

#[path = "support/worker_bench.rs"]
#[allow(dead_code, reason = "each test binary uses a part of the bench")]
mod bench;

use std::path::Path;
use std::time::{Duration, Instant};

use bench::s3_support::S3Fixture;
use bench::{Bench, SNAPSHOTS, commit};
use ratatoskr_vault_core::retention::PinSource;
use ratatoskr_vault_persistence::WorkTask;
use uuid::Uuid;

const BY_STATUS: &str = "select count(*) from git_vault.snapshots
     where target_id = $1 and status = 'deleted'";

const PLANNED: &str = "select count(*) from git_vault.deletion_plans
     where target_id = $1 and status = 'planned'";

/// Every blob on the disk of this host.
fn blobs(root: &Path) -> usize {
    let mut found = 0;
    for entry in std::fs::read_dir(root).expect("the store") {
        let path = entry.expect("an entry").path();
        found += if path.is_dir() { blobs(&path) } else { 1 };
    }
    found
}

/// The program check of the retention: old bundles go from this host and from S3, the last good
/// ones stay with their whole manifest chain, a pin wins, and the mirror is never touched.
#[tokio::test(flavor = "multi_thread")]
async fn old_snapshots_go_after_their_grace_and_the_rest_still_proves_itself() {
    let s3 = S3Fixture::start().await;
    let mut bench = Bench::new().await.with_replica(&s3);
    bench.config.retention.keep_last_restorable = 1;
    bench.config.retention.minimum_age_seconds = 0;
    bench.config.retention.grace_seconds = 3;
    // Each check reads both kept snapshots again, and with them the chain of all manifests.
    let checks = bench.config.verification.as_mut().expect("the section");
    checks.verification_frequency_seconds = 1;
    let source = bench.repository("kept", 1);
    let target = bench.deliver("kept", |_policy| {}).await;
    let worker = bench.start();
    bench.wait_for(target, "healthy", None).await;
    for number in 0..3 {
        commit(&source, &format!("more-{number}"));
        bench.run_again(target, WorkTask::Mirror).await;
        bench.run_again(target, WorkTask::Copy).await;
        if number == 0 {
            let first: Uuid = sqlx::query_scalar(
                "select snapshot_id from git_vault.snapshots where target_id = $1
                 order by created_at limit 1",
            )
            .bind(target)
            .fetch_one(bench.fixture.pool())
            .await
            .expect("the first snapshot");
            bench
                .fixture
                .database
                .pin_snapshot(first, PinSource::User, "keep-this", Uuid::now_v7())
                .await
                .expect("the pin");
        }
    }
    bench.run_again(target, WorkTask::Drill).await;
    let started = Instant::now();
    while bench.count(BY_STATUS, target).await < 2 {
        assert!(started.elapsed() < Duration::from_secs(30), "two must go");
        bench.run_again(target, WorkTask::Retention).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    bench.run_again(target, WorkTask::Retention).await;
    assert_eq!(
        bench.count(BY_STATUS, target).await,
        2,
        "four, one pinned, one newest"
    );
    assert_eq!(bench.count(PLANNED, target).await, 0);
    // Two bundles stay, and all four manifests, because each names the one before it.
    assert_eq!(blobs(&bench.root.join("blobs")), 6);
    assert_eq!(s3.object_count(), 6);

    bench.run_again(target, WorkTask::Verify).await;
    bench.run_again(target, WorkTask::Drill).await;
    bench.wait_for(target, "healthy", None).await;
    let mirrors = bench.root.join("mirror/mirrors");
    assert!(mirrors.is_dir(), "the mirror stays");
    commit(&source, "after");
    bench.run_again(target, WorkTask::Mirror).await;
    bench.wait_for(target, "healthy", None).await;
    worker.stop().await;
    bench.finish().await;
}

/// The newest snapshot is good on this host, but S3 has only the one before it.
#[tokio::test(flavor = "multi_thread")]
async fn the_last_copy_in_s3_stays_until_a_newer_one_is_there() {
    let s3 = S3Fixture::start().await;
    let mut bench = Bench::new().await.with_replica(&s3);
    bench.config.retention.keep_last_restorable = 1;
    bench.config.retention.minimum_age_seconds = 0;
    let source = bench.repository("copied", 1);
    let target = bench.deliver("copied", |_policy| {}).await;
    let worker = bench.start();
    bench.wait_for(target, "healthy", None).await;
    commit(&source, "second");
    bench.run_again(target, WorkTask::Mirror).await;
    bench.run_again(target, WorkTask::Copy).await;
    bench.run_again(target, WorkTask::Drill).await;
    worker.stop().await;
    sqlx::query(
        "delete from git_vault.replica_placements where artifact_id in (
             select artifact_id from git_vault.snapshot_artifacts where snapshot_id = (
                 select snapshot_id from git_vault.snapshots where target_id = $1
                 order by created_at desc limit 1))",
    )
    .bind(target)
    .execute(bench.fixture.pool())
    .await
    .expect("the newest snapshot has no copy");
    let policy = bench.config.retention.policy();
    let database = &bench.fixture.database;
    sqlx::query("update git_vault.deletion_plans set status = 'cancelled', cancelled_at = now()")
        .execute(bench.fixture.pool())
        .await
        .expect("no plan is left");
    database
        .apply_retention(target, policy)
        .await
        .expect("a pass");
    assert_eq!(bench.count(PLANNED, target).await, 0);

    let worker = bench.start();
    bench.run_again(target, WorkTask::Copy).await;
    bench.run_again(target, WorkTask::Retention).await;
    assert_eq!(bench.count(PLANNED, target).await, 1);
    worker.stop().await;
    bench.finish().await;
}

/// The kept snapshot can lose its place: a plan is called off when its snapshot is needed again.
#[tokio::test(flavor = "multi_thread")]
async fn a_plan_is_called_off_when_the_newer_snapshot_fails_its_check() {
    let mut bench = Bench::new().await;
    bench.config.retention.keep_last_restorable = 1;
    bench.config.retention.minimum_age_seconds = 0;
    let source = bench.repository("needed", 1);
    let target = bench.deliver("needed", |_policy| {}).await;
    let worker = bench.start();
    bench.wait_for(target, "healthy", None).await;
    commit(&source, "second");
    bench.run_again(target, WorkTask::Mirror).await;
    bench.run_again(target, WorkTask::Drill).await;
    bench.run_again(target, WorkTask::Retention).await;
    assert_eq!(bench.count(PLANNED, target).await, 1);

    sqlx::query(
        "insert into git_vault.integrity_checks
         select (jsonb_populate_record(checks, jsonb_build_object(
             'check_id', $2::uuid, 'outcome', 'failed', 'failure_class', 'hash_mismatch',
             'started_at', now(), 'finished_at', now()))).*
         from git_vault.integrity_checks checks join git_vault.snapshots using (snapshot_id)
         where target_id = $1 order by created_at desc limit 1",
    )
    .bind(target)
    .bind(Uuid::now_v7())
    .execute(bench.fixture.pool())
    .await
    .expect("a later check failed");
    bench.run_again(target, WorkTask::Retention).await;
    assert_eq!(bench.count(PLANNED, target).await, 0);
    let cancelled = "select count(*) from git_vault.retention_audit
        where target_id = $1 and event_kind = 'plan' and outcome = 'cancelled'";
    assert_eq!(bench.count(cancelled, target).await, 1);
    worker.stop().await;
    bench.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_disk_refuses_a_clone_and_a_snapshot_before_they_start() {
    let mut bench = Bench::new().await;
    let source = bench.repository("disk", 1);
    let target = bench.deliver("disk", |_policy| {}).await;
    let worker = bench.start();
    bench.wait_for(target, "healthy", None).await;
    worker.stop().await;

    // No disk of a test host is that large.
    let room = bench.config.mirror.as_mut().expect("the mirror section");
    room.min_free_bytes = u64::MAX;
    commit(&source, "second");
    let new = bench.deliver("absent", |_policy| {}).await;
    let worker = bench.start();
    bench
        .wait_for(new, "degraded", Some("vault.storage.disk_full"))
        .await;
    bench.run_again(target, WorkTask::Mirror).await;
    bench
        .wait_for(target, "degraded", Some("vault.storage.disk_full"))
        .await;
    assert_eq!(bench.count(SNAPSHOTS, target).await, 1);
    worker.stop().await;
    bench.finish().await;
}

/// Vault cannot delete in a bucket that the configuration no longer has. The disk of this host is
/// freed anyway, and the target does not stay degraded for ever.
#[tokio::test(flavor = "multi_thread")]
async fn a_bucket_that_is_gone_holds_no_local_bytes_back() {
    let s3 = S3Fixture::start().await;
    let mut bench = Bench::new().await.with_replica(&s3);
    bench.config.retention.keep_last_restorable = 1;
    bench.config.retention.minimum_age_seconds = 0;
    bench.config.retention.grace_seconds = 1;
    let source = bench.repository("moved", 1);
    let target = bench.deliver("moved", |_policy| {}).await;
    let worker = bench.start();
    bench.wait_for(target, "healthy", None).await;
    commit(&source, "second");
    bench.run_again(target, WorkTask::Mirror).await;
    bench.run_again(target, WorkTask::Copy).await;
    bench.run_again(target, WorkTask::Drill).await;
    bench.run_again(target, WorkTask::Retention).await;
    worker.stop().await;

    bench.config.replicas = None;
    let before = blobs(&bench.root.join("blobs"));
    let bytes = bench.fixture.database.stored_snapshot_bytes().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let worker = bench.start();
    for _run in 0..2 {
        bench.run_again(target, WorkTask::Retention).await;
    }
    bench.wait_for(target, "healthy", None).await;
    let waiting = "select count(*) from git_vault.deletion_plans
        where target_id = $1 and status = 'replica_deleting'";
    assert_eq!(bench.count(waiting, target).await, 1);
    assert_eq!(blobs(&bench.root.join("blobs")), before - 1);
    let left = bench.fixture.database.stored_snapshot_bytes().await;
    assert!(left.expect("a sum") < bytes.expect("a sum"));
    worker.stop().await;
    bench.finish().await;
}

/// An operator sees the snapshots of a repository, pins one with a reason and releases it. The
/// commands use the configuration of the service and start nothing.
#[tokio::test(flavor = "multi_thread")]
async fn an_operator_pins_and_releases_a_snapshot_with_the_binary() {
    let bench = Bench::new().await;
    bench.repository("kept", 1);
    let target = bench.deliver("kept", |_policy| {}).await;
    let worker = bench.start();
    bench.wait_for(target, "healthy", None).await;
    worker.stop().await;
    let vault = |arguments: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_ratatoskr-vault"))
            .args(arguments)
            .env_clear()
            .env("RATATOSKR__DATABASE__URL", bench.fixture.url())
            .output()
            .expect("the command runs");
        assert!(output.stdout.is_empty(), "stdout belongs to the log");
        let text = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.code().unwrap_or(-1), text)
    };
    let snapshot: Uuid = sqlx::query_scalar("select snapshot_id from git_vault.snapshots")
        .fetch_one(bench.fixture.pool())
        .await
        .expect("the snapshot");
    let snapshot = snapshot.to_string();

    let (code, listed) = vault(&["pins", "PO4YKA/kept"]);
    assert_eq!(code, 0, "{listed}");
    assert!(
        listed.contains(&snapshot) && listed.contains("no pin"),
        "{listed}"
    );
    let (code, pinned) = vault(&["pin", &snapshot, "before", "the", "audit"]);
    assert_eq!(code, 0, "{pinned}");
    let (_, listed) = vault(&["pins", &target.to_string()]);
    assert!(listed.contains("operator: before the audit"), "{listed}");
    let pin = pinned.split_whitespace().last().expect("the pin id");
    assert!(listed.contains(pin), "{listed}");
    assert_eq!(vault(&["unpin", pin]).0, 0);
    assert!(vault(&["pins", "po4yka/kept"]).1.contains("no pin"));

    for (arguments, code) in [
        (vec!["unpin", pin], 1),
        (vec!["pins", "po4yka/other"], 1),
        (vec!["pin", &Uuid::now_v7().to_string(), "reason"], 1),
        (vec!["pin", &snapshot], 64),
        (vec!["pin", &snapshot, "two\nlines"], 64),
        (vec!["pins", "no-owner"], 64),
        (vec!["unpin", "all"], 64),
        (vec!["remove", &snapshot], 64),
    ] {
        let (ended, text) = vault(&arguments);
        assert_eq!(ended, code, "{arguments:?}: {text}");
        assert_ne!(text, "");
    }
    bench.finish().await;
}
