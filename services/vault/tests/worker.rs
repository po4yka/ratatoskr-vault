//! The worker against real Git repositories, a real database and a local S3 double.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "assertions in a test binary"
)]

#[path = "support/worker_bench.rs"]
#[allow(dead_code, reason = "each test binary uses a part of the bench")]
mod bench;

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::{Duration, Instant};

use bench::s3_support::S3Fixture;
use bench::{Bench, MIB, PASSED_DRILLS, SNAPSHOTS, commit, git, policy};
use ratatoskr_vault_persistence::{WorkEnd, WorkTask};
use uuid::Uuid;

/// The titles of the notifications that wait for the bus.
async fn notifications(bench: &Bench) -> Vec<String> {
    sqlx::query_scalar(
        "select payload->'payload'->>'title' from git_vault.outbox
         where subject = 'evt.platform.notification.raised.v1' order by position",
    )
    .fetch_all(bench.fixture.pool())
    .await
    .expect("the outbox")
}

/// The first run with a policy that is much larger than the disk: the small ones are preserved, the
/// rest is degraded, and the user hears of it once and by name only of the repository that alone is
/// too large.
#[tokio::test(flavor = "multi_thread")]
async fn a_policy_that_does_not_fit_raises_one_notification_for_its_cause() {
    let mut bench = Bench::new().await;
    let user = Uuid::now_v7();
    let limits = bench.config.mirror.as_mut().expect("the mirror section");
    limits.per_mirror_max_bytes = MIB;
    limits.global_max_bytes = MIB + MIB / 4;
    let huge = bench.repository("huge", 1);
    let mut noise = 1_u64;
    let bytes: Vec<u8> = std::iter::repeat_with(|| {
        noise = noise
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (noise >> 56) as u8
    })
    .take(3 * 1024 * 1024)
    .collect();
    std::fs::write(huge.join("noise"), bytes).expect("a large file");
    commit(&huge, "large");
    let deliver = async |name: &str| {
        bench
            .deliver(name, |policy| policy.repository.user_ids = vec![user])
            .await
    };
    let huge = deliver("huge").await;
    for number in 0..50 {
        let name = format!("small-{number}");
        bench.repository(&name, 1);
        deliver(&name).await;
    }
    let worker = bench.start();
    bench
        .wait_for(huge, "degraded", Some("vault.repository.too_large"))
        .await;
    let started = Instant::now();
    loop {
        // A clone that finds no room because of the other clones comes back after 5 minutes.
        sqlx::query(
            "update git_vault.target_work set due_at = now()
             where task = 'mirror' and lease_owner is null and due_at < now() + interval '5 min'",
        )
        .execute(bench.fixture.pool())
        .await
        .expect("the wait ends");
        let open: i64 = sqlx::query_scalar(
            "select count(*) from git_vault.targets where status not in ('healthy', 'degraded')",
        )
        .fetch_one(bench.fixture.pool())
        .await
        .expect("the open targets");
        if open == 0 {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(60), "{open} open");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    worker.stop().await;
    let refused: i64 = sqlx::query_scalar(
        "select count(*) from git_vault.targets
         where degraded_reason = 'vault.storage.quota_exceeded'",
    )
    .fetch_one(bench.fixture.pool())
    .await
    .expect("the refused targets");
    assert!((2..50).contains(&refused), "{refused} did not fit");
    let mut titles = notifications(&bench).await;
    titles.sort();
    assert_eq!(titles.len(), 2, "{titles:?}");
    assert!(titles.iter().any(|title| title.contains("po4yka/huge")));
    bench.finish().await;
}

/// The plan check of the program: after the loss of the source, of the mirror and of every local
/// blob, the copy in S3 alone gives the repository back.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_becomes_healthy_and_comes_back_from_s3_alone() {
    let s3 = S3Fixture::start().await;
    let bench = Bench::new().await.with_replica(&s3);
    // More than 1000 objects: a loose file for each, and an object list longer than one pipe.
    let source = bench.repository("large", 1);
    for number in 0..1100 {
        std::fs::write(source.join(format!("many-{number}")), number.to_string()).expect("a file");
    }
    commit(&source, "last");
    let target = bench.deliver("large", |_policy| {}).await;
    let worker = bench.start();
    bench.wait_for(target, "healthy", None).await;

    let moves: Vec<String> = sqlx::query_scalar(
        "select payload->>'to_status' from git_vault.events
         where aggregate_id = $1 and event_type = 'vault.target.state_changed.v1'
         order by recorded_at, event_id",
    )
    .bind(target.to_string())
    .fetch_all(bench.fixture.pool())
    .await
    .expect("the events");
    assert_eq!(moves.first().map(String::as_str), Some("requested"));
    assert_eq!(moves.last().map(String::as_str), Some("healthy"));
    for state in ["cloning", "ready", "snapshotting", "verifying"] {
        assert!(moves.iter().any(|to| to == state), "{state}: {moves:?}");
    }

    std::fs::remove_dir_all(&source).expect("the source is lost");
    std::fs::remove_dir_all(bench.root.join("mirror")).expect("the mirror is lost");
    std::fs::remove_dir_all(bench.root.join("blobs")).expect("the local blobs are lost");
    let before = bench.count(PASSED_DRILLS, target).await;
    bench.run_again(target, WorkTask::Drill).await;
    assert_eq!(bench.count(PASSED_DRILLS, target).await, before + 1);
    let from_replica: bool = sqlx::query_scalar(
        "select replica_target_id is not null from git_vault.restore_drills
         order by started_at desc limit 1",
    )
    .fetch_one(bench.fixture.pool())
    .await
    .expect("the last drill");
    assert!(from_replica, "no local byte was left to restore from");
    assert_eq!(bench.state(target).await.0, "healthy");
    worker.stop().await;
    bench.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_makes_one_more_snapshot_and_no_change_makes_none() {
    let bench = Bench::new().await;
    let source = bench.repository("steady", 1);
    let target = bench.deliver("steady", |_policy| {}).await;
    let worker = bench.start();
    bench.wait_for(target, "healthy", None).await;
    bench.run_again(target, WorkTask::Mirror).await;
    assert_eq!(bench.count(SNAPSHOTS, target).await, 1);

    commit(&source, "second");
    bench.run_again(target, WorkTask::Mirror).await;
    assert_eq!(bench.count(SNAPSHOTS, target).await, 2);
    bench.wait_for(target, "healthy", None).await;
    worker.stop().await;
    bench.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn targets_that_fail_name_their_reason_and_block_no_other() {
    let bench = Bench::new().await;
    bench.repository("good", 1);
    bench.repository("secret", 1);
    bench.repository("objects", 1);
    let gone = bench.deliver("gone", |_policy| {}).await;
    let private = bench.deliver("secret", |_policy| {}).await;
    bench
        .fixture
        .database
        .remember_credential(private)
        .await
        .expect("GitHub asked for a login before");
    let unknown = bench
        .deliver("unknown", |policy| policy.repository.source = None)
        .await;
    let objects = bench
        .deliver("objects", |policy| {
            policy.preservation_level = "git_mirror_with_lfs".to_owned();
        })
        .await;
    let good = bench.deliver("good", |_policy| {}).await;
    let worker = bench.start();
    bench.wait_for(good, "healthy", None).await;
    bench
        .wait_for(gone, "degraded", Some("vault.repository.unavailable"))
        .await;
    bench
        .wait_for(private, "degraded", Some("vault.auth.required"))
        .await;
    bench
        .wait_for(unknown, "degraded", Some("vault.source.unknown"))
        .await;
    bench
        .wait_for(objects, "degraded", Some("vault.collector.unsupported"))
        .await;
    let soon: i64 = sqlx::query_scalar(
        "select count(*) from git_vault.target_work
         where consecutive_failures > 0 and due_at < now() + interval '23 hours'",
    )
    .fetch_one(bench.fixture.pool())
    .await
    .expect("the due times");
    assert_eq!(soon, 0, "a person must act first, so nothing retries soon");
    assert_eq!(bench.count(PASSED_DRILLS, good).await, 1);
    worker.stop().await;
    bench.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_disappears_keeps_its_copy_and_its_drills() {
    let bench = Bench::new().await;
    let source = bench.repository("vanishing", 1);
    let target = bench.deliver("vanishing", |_policy| {}).await;
    let worker = bench.start();
    bench.wait_for(target, "healthy", None).await;
    std::fs::remove_dir_all(&source).expect("the source disappears");
    bench.run_again(target, WorkTask::Mirror).await;
    bench
        .wait_for(target, "degraded", Some("vault.repository.unavailable"))
        .await;

    let drills = bench.count(PASSED_DRILLS, target).await;
    bench.run_again(target, WorkTask::Drill).await;
    bench.run_again(target, WorkTask::Verify).await;
    assert_eq!(bench.count(PASSED_DRILLS, target).await, drills + 1);
    assert_eq!(bench.count(SNAPSHOTS, target).await, 1);
    assert_eq!(
        bench.state(target).await,
        (
            "degraded".to_owned(),
            Some("vault.repository.unavailable".to_owned())
        )
    );
    worker.stop().await;
    bench.finish().await;
}

/// A process died in the middle of its work: its lease ends, its files go, and the work is done.
#[tokio::test(flavor = "multi_thread")]
async fn work_of_a_dead_process_is_done_by_the_next_one() {
    let bench = Bench::new().await;
    bench.repository("resumed", 1);
    let target = bench.deliver("resumed", |_policy| {}).await;
    let dead = Uuid::now_v7();
    let claimed = bench
        .fixture
        .database
        .claim_work(dead, Duration::from_secs(2), &WorkTask::ALL)
        .await
        .expect("the claim runs");
    assert!(claimed.is_some_and(|work| work.target_id == target));
    let leftover = bench.root.join("work/runs/dead");
    std::fs::create_dir_all(&leftover).expect("the files of the dead process");

    let worker = bench.start();
    // The retry waits a minute, so that work which kills its process does not kill the next one.
    bench
        .wait_for(target, "degraded", Some("vault.operation.interrupted"))
        .await;
    sqlx::query("update git_vault.target_work set due_at = now() where target_id = $1")
        .bind(target)
        .execute(bench.fixture.pool())
        .await
        .expect("the minute passes");
    bench.wait_for(target, "healthy", None).await;
    assert!(!leftover.exists(), "the files of the dead process are gone");
    worker.stop().await;
    bench.finish().await;
}

/// A stop returns the work at once, so the next process does not wait for a lease.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_hands_the_work_back_and_costs_no_failure() {
    let bench = Bench::new().await;
    bench.repository("stopped", 1);
    let target = bench.deliver("stopped", |_policy| {}).await;
    for pause in [120, 250, 400] {
        let worker = bench.start();
        tokio::time::sleep(Duration::from_millis(pause)).await;
        worker.stop().await;
        let (leased, failures): (i64, i64) = sqlx::query_as(
            "select count(lease_owner), coalesce(sum(consecutive_failures), 0)::bigint
             from git_vault.target_work where target_id = $1",
        )
        .bind(target)
        .fetch_one(bench.fixture.pool())
        .await
        .expect("the work rows");
        assert_eq!((leased, failures), (0, 0));
    }
    let worker = bench.start();
    bench.wait_for(target, "healthy", None).await;
    worker.stop().await;
    bench.finish().await;
}

/// Copies that hang on a slow line. They leave room for the clone of another repository, and a stop
/// aborts them at once: no part stays in the bucket, and the copy is due again without a failure.
#[tokio::test(flavor = "multi_thread")]
async fn slow_copies_hold_up_no_clone_and_no_stop() {
    let s3 = S3Fixture::start().await;
    s3.stall_parts();
    let mut bench = Bench::new().await.with_replica(&s3);
    for target in bench
        .config
        .replicas
        .iter_mut()
        .flat_map(|replicas| replicas.targets.values_mut())
    {
        target.request_timeout_seconds = 600;
        target.attempt_timeout_seconds = 600;
    }
    let worker = bench.start();
    // As many repositories as the worker has jobs, and one that comes when all could be copies.
    for name in ["slow-a", "slow-b", "slow-c", "slow-d"] {
        bench.repository(name, 1);
        let target = bench.deliver(name, |_policy| {}).await;
        wait_for_snapshot(&bench, target).await;
    }
    assert!(s3.open_uploads() > 0, "a copy is on its way");
    bench.repository("late", 1);
    let late = bench.deliver("late", |_policy| {}).await;
    wait_for_snapshot(&bench, late).await;

    let stopping = Instant::now();
    worker.stop().await;

    assert!(stopping.elapsed() < Duration::from_secs(10));
    assert_eq!(s3.open_uploads(), 0, "{:?}", s3.requests());
    let (leased, failures, running): (i64, i64, i64) = sqlx::query_as(
        "select count(lease_owner), coalesce(sum(consecutive_failures), 0)::bigint,
                (select count(*) from git_vault.replication_attempts where outcome = 'running')
         from git_vault.target_work",
    )
    .fetch_one(bench.fixture.pool())
    .await
    .expect("the work rows");
    assert_eq!((leased, failures, running), (0, 0, 0));
    bench.finish().await;
}

/// Waits until a target has a snapshot. A copy may still hold the target after that.
async fn wait_for_snapshot(bench: &Bench, target: Uuid) {
    let started = Instant::now();
    while bench.count(SNAPSHOTS, target).await == 0 {
        assert!(started.elapsed() < Duration::from_secs(30), "no snapshot");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wiki_is_a_target_of_its_own() {
    let bench = Bench::new().await;
    bench.repository("documented", 1);
    bench.repository("documented.wiki", 1);
    let parent = bench
        .deliver("documented", |policy| policy.include_wiki = Some(true))
        .await;
    let worker = bench.start();
    bench.wait_for(parent, "healthy", None).await;
    let child: Uuid =
        sqlx::query_scalar("select target_id from git_vault.targets where target_kind = 'wiki'")
            .fetch_one(bench.fixture.pool())
            .await
            .expect("the wiki is enrolled");
    bench.wait_for(child, "healthy", None).await;
    worker.stop().await;
    bench.finish().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_policy_that_ends_during_the_work_is_no_failure() {
    let bench = Bench::new().await;
    bench.repository("withdrawn", 1);
    let target = bench.deliver("withdrawn", |_policy| {}).await;
    let owner = Uuid::now_v7();
    let work = bench
        .fixture
        .database
        .claim_work(owner, Duration::from_mins(1), &WorkTask::ALL)
        .await
        .expect("the claim runs")
        .expect("the mirror is due");
    sqlx::query("update git_vault.targets set status = 'excluded' where target_id = $1")
        .bind(target)
        .execute(bench.fixture.pool())
        .await
        .expect("the policy ends");
    bench
        .fixture
        .database
        .finish_work(
            &work,
            WorkEnd::Later {
                next: Duration::from_hours(1),
            },
        )
        .await
        .expect("the work ends");
    assert_eq!(bench.state(target).await, ("excluded".to_owned(), None));
    bench.finish().await;
}

/// A rename keeps the mirror and changes its address. A history that was replaced as a whole gives
/// a new snapshot, and the earlier one stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_keeps_the_mirror_and_a_replaced_history_keeps_the_old_snapshot() {
    let bench = Bench::new().await;
    let source = bench.repository("before", 1);
    let target = bench.deliver("before", |_policy| {}).await;
    let worker = bench.start();
    bench.wait_for(target, "healthy", None).await;

    let renamed = bench.root.join("provider/po4yka/after.git");
    std::fs::rename(&source, &renamed).expect("the repository is renamed");
    git(&["checkout", "-q", "--orphan", "fresh"], &renamed);
    commit(&renamed, "rewritten");
    git(&["branch", "-M", "fresh", "main"], &renamed);
    let mut policy = policy("after");
    policy.policy_revision = Some(2);
    let same = bench
        .fixture
        .database
        .ingest_delivery("github", "before", "test", Uuid::now_v7(), &policy)
        .await
        .expect("the delivery is stored");
    assert_eq!(same, target);
    bench
        .fixture
        .database
        .ensure_target_work(target, false)
        .await
        .expect("the rename makes the mirror due");
    let started = Instant::now();
    while bench.count(SNAPSHOTS, target).await < 2 {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "a new snapshot"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    bench.wait_for(target, "healthy", None).await;
    let stored: String =
        sqlx::query_scalar("select storage_path from git_vault.mirrors where target_id = $1")
            .bind(target)
            .fetch_one(bench.fixture.pool())
            .await
            .expect("one mirror");
    let mirror = bench.root.join("mirror").join(stored);
    let config = std::fs::read_to_string(mirror.join("config")).expect("the mirror config");
    assert!(config.contains("/after.git"), "{config}");
    assert_eq!(
        bench
            .count(
                "select count(*) from git_vault.integrity_checks
                 join git_vault.snapshots using (snapshot_id)
                 where target_id = $1 and outcome = 'passed'",
                target
            )
            .await,
        2,
        "the snapshot of the old history is kept with its proof"
    );
    worker.stop().await;
    bench.finish().await;
}

/// The ref names of every stored manifest.
fn preserved_refs(directory: &Path) -> Vec<Vec<String>> {
    let mut all = Vec::new();
    for entry in std::fs::read_dir(directory).expect("the blobs") {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            all.extend(preserved_refs(&path));
        } else if let Ok(serde_json::Value::Object(manifest)) =
            serde_json::from_slice(&std::fs::read(&path).expect("a blob"))
        {
            let refs = manifest.get("refs").and_then(serde_json::Value::as_array);
            let refs = refs.expect("the refs of a manifest");
            all.push(
                refs.iter()
                    .map(|entry| {
                        entry
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .expect("a name")
                            .to_owned()
                    })
                    .collect(),
            );
        }
    }
    all
}

/// Git cannot hold `topic` and `topic/one` together. When the source replaces one by the other, the
/// old refs go from the mirror, and a checked snapshot has them before that.
#[tokio::test(flavor = "multi_thread")]
async fn a_ref_that_the_source_deleted_goes_only_when_it_blocks_and_after_a_snapshot() {
    let bench = Bench::new().await;
    let source = bench.repository("refs", 1);
    for branch in ["topic", "nested/one", "deleted"] {
        git(&["branch", branch], &source);
    }
    let target = bench.deliver("refs", |_policy| {}).await;
    let worker = bench.start();
    bench.wait_for(target, "healthy", None).await;

    git(&["branch", "-D", "deleted"], &source);
    commit(&source, "second");
    bench.run_again(target, WorkTask::Mirror).await;
    assert_eq!(bench.count(SNAPSHOTS, target).await, 2);
    let has = |refs: &[String], branch: &str| refs.contains(&format!("refs/heads/{branch}"));
    let manifests = preserved_refs(&bench.root.join("blobs"));
    assert!(manifests.iter().all(|refs| has(refs, "deleted")));

    // Both directions, and one new commit that the blocked fetch can still bring.
    git(&["branch", "-D", "topic", "nested/one"], &source);
    git(&["branch", "topic/one"], &source);
    git(&["branch", "nested"], &source);
    commit(&source, "third");
    bench.run_again(target, WorkTask::Mirror).await;
    bench.wait_for(target, "healthy", None).await;

    let manifests = preserved_refs(&bench.root.join("blobs"));
    let new: Vec<_> = manifests
        .iter()
        .filter(|refs| has(refs, "topic/one"))
        .collect();
    assert_eq!(new.len(), 1, "{manifests:?}");
    assert!(
        new.iter()
            .all(|refs| has(refs, "nested") && !has(refs, "topic"))
    );
    assert!(
        manifests
            .iter()
            .any(|refs| has(refs, "topic") && has(refs, "nested/one") && has(refs, "deleted")),
        "{manifests:?}"
    );
    let unproved = "select count(*) from git_vault.snapshots where target_id = $1 and not exists (
        select 1 from git_vault.integrity_checks checks
        where checks.snapshot_id = snapshots.snapshot_id and outcome = 'passed')";
    assert_eq!(bench.count(unproved, target).await, 0);
    worker.stop().await;
    bench.finish().await;
}

/// GitHub limits an address and not a repository: after the first refusal the other clones wait.
#[tokio::test(flavor = "multi_thread")]
async fn a_rate_limit_pauses_every_clone_and_not_only_the_refused_one() {
    let mut bench = Bench::new().await;
    let limited = bench.root.join("limited-git");
    std::fs::write(
        &limited,
        "#!/bin/sh\necho 'error: 429' >&2\necho call >> \"$0.log\"\nexit 128\n",
    )
    .expect("the script");
    std::fs::set_permissions(&limited, std::fs::Permissions::from_mode(0o755)).expect("its mode");
    bench.config.git.binary = limited;
    for number in 0..20 {
        bench
            .deliver(&format!("limited-{number}"), |_policy| {})
            .await;
    }
    let worker = bench.start();
    tokio::time::sleep(Duration::from_secs(2)).await;
    worker.stop().await;
    let calls = std::fs::read_to_string(bench.root.join("limited-git.log")).expect("the calls");
    assert!((1..=4).contains(&calls.lines().count()), "{calls}");
    bench.finish().await;
}

/// The active automatic pins: the snapshot, the pin, and the number of the snapshot by age.
async fn protections(bench: &Bench, target: Uuid) -> Vec<(Uuid, Uuid, i64)> {
    sqlx::query_as(
        "select snapshot_id, pin_id, number from git_vault.snapshot_pins
         join (select snapshot_id, row_number() over (order by created_at) as number
               from git_vault.snapshots where target_id = $1) numbered using (snapshot_id)
         where source = 'replaced_history' and revoked_at is null",
    )
    .bind(target)
    .fetch_all(bench.fixture.pool())
    .await
    .expect("the pins")
}

/// Only the owner can tell a forced push from another repository under the same name. The branch
/// that the new repository does not have stays in the mirror and must not hide the replacement.
#[tokio::test(flavor = "multi_thread")]
async fn a_history_that_was_replaced_is_told_once() {
    let bench = Bench::new().await;
    let user = Uuid::now_v7();
    let source = bench.repository("replaced", 2);
    git(&["branch", "only-in-the-old-one"], &source);
    let target = bench
        .deliver("replaced", |policy| {
            policy.repository.user_ids = vec![user];
        })
        .await;
    let worker = bench.start();
    bench.wait_for(target, "healthy", None).await;

    // Neither a rewritten branch nor a branch with its own first commit replaces the history.
    git(&["reset", "-q", "--hard", "HEAD~1"], &source);
    commit(&source, "rewritten");
    git(&["checkout", "-q", "--orphan", "pages"], &source);
    commit(&source, "page");
    git(&["checkout", "-q", "main"], &source);
    bench.run_again(target, WorkTask::Mirror).await;
    assert_eq!(notifications(&bench).await, Vec::<String>::new());

    std::fs::remove_dir_all(&source).expect("the old repository goes");
    let source = bench.repository("replaced", 0);
    commit(&source, "another project");
    bench.run_again(target, WorkTask::Mirror).await;
    let told = notifications(&bench).await;
    assert_eq!(told, ["The history of po4yka/replaced was replaced"]);
    let protected = protections(&bench, target).await;
    assert_eq!(protected.len(), 1);
    let (snapshot, pin, number) = protected[0];
    assert_eq!(number, 2, "the last snapshot before the replacement");
    let message: String =
        sqlx::query_scalar("select payload->'payload'->>'message' from git_vault.outbox")
            .fetch_one(bench.fixture.pool())
            .await
            .expect("the notification");
    assert!(message.contains(&snapshot.to_string()), "{message}");
    assert!(message.contains(&format!("ratatoskr-vault unpin {pin}")));

    commit(&source, "goes on");
    bench.run_again(target, WorkTask::Mirror).await;
    assert_eq!(notifications(&bench).await.len(), 1);
    assert_eq!(bench.count(SNAPSHOTS, target).await, 4);

    // A repository that replaces its history all the time is told once in 30 days.
    for (days, news) in [(29, 1), (31, 2)] {
        std::fs::remove_dir_all(&source).expect("the old repository goes");
        let source = bench.repository("replaced", 0);
        commit(&source, &format!("after {days} days"));
        sqlx::query("update git_vault.mirrors set replaced_at = now() - $1 * interval '1 day'")
            .bind(days)
            .execute(bench.fixture.pool())
            .await
            .expect("time passes");
        bench.run_again(target, WorkTask::Mirror).await;
        assert_eq!(notifications(&bench).await.len(), news);
        // The first one is the valuable one, and a hostile source must not fill the disk.
        assert_eq!(protections(&bench, target).await, protected);
    }
    bench.run_again(target, WorkTask::Retention).await;

    // After a person released it, the next replacement protects and tells again.
    let database = &bench.fixture.database;
    database
        .revoke_snapshot_pin(pin, Uuid::now_v7())
        .await
        .expect("the release");
    std::fs::remove_dir_all(&source).expect("the old repository goes");
    let source = bench.repository("replaced", 0);
    commit(&source, "after the release");
    bench.run_again(target, WorkTask::Mirror).await;
    assert_eq!(notifications(&bench).await.len(), 3);
    assert_ne!(protections(&bench, target).await, protected);
    bench.wait_for(target, "healthy", None).await;
    worker.stop().await;
    bench.finish().await;
}
