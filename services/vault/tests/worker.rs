//! The worker against real Git repositories, a real database and a local S3 double.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "assertions in a test binary"
)]

#[path = "../../../crates/blobstore/tests/support/mod.rs"]
#[allow(dead_code, reason = "each test binary uses a part of the double")]
mod s3_support;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ratatoskr_vault::worker::{self, WorkerSettings};
use ratatoskr_vault_core::config::{
    MirrorLifecycleConfig, ReplicaTargetConfig, ReplicasConfig, SnapshotsConfig, VaultConfig,
    VerificationConfig,
};
use ratatoskr_vault_core::delivery::{
    Cadence, RepositoryFacts, RepositorySource, ValidatedDelivery,
};
use ratatoskr_vault_core::snapshot::ManifestSigningKey;
use ratatoskr_vault_http::RuntimeState;
use ratatoskr_vault_persistence::test_support::TestDatabase;
use ratatoskr_vault_persistence::{WorkEnd, WorkTask};
use s3_support::S3Fixture;
use secrecy::SecretString;
use tokio::task::JoinHandle;
use uuid::Uuid;

const SEED: [u8; 32] = [7; 32];
const MIB: u64 = 1024 * 1024;

/// One test: a database, a directory, and local repositories in the place of the provider.
struct Bench {
    fixture: TestDatabase,
    root: PathBuf,
    config: VaultConfig,
}

/// A running worker.
struct Running {
    state: RuntimeState,
    task: JoinHandle<()>,
}

impl Running {
    async fn stop(self) {
        self.state.stop().cancel();
        tokio::time::timeout(Duration::from_secs(30), self.task)
            .await
            .expect("the worker stops")
            .expect("the worker does not panic");
    }
}

impl Bench {
    async fn new() -> Self {
        let root = std::env::temp_dir().join(format!("vault-worker-{}", Uuid::now_v7()));
        std::fs::create_dir_all(root.join("provider/po4yka")).expect("the provider directory");
        let key = ManifestSigningKey::from_seed(SEED)
            .expect("the fixture key")
            .verification_key();
        let mut config = VaultConfig::defaults();
        config.git.binary = git_binary();
        config.mirror = Some(MirrorLifecycleConfig {
            root: root.join("mirror"),
            work_root: root.join("work"),
            per_mirror_max_bytes: 512 * MIB,
            global_max_bytes: 4096 * MIB,
            max_concurrent_operations: 4,
        });
        config.snapshots = Some(SnapshotsConfig {
            root: root.join("blobs"),
            max_bundle_bytes: 64 * MIB,
            global_max_bytes: 256 * MIB,
        });
        config.verification = Some(VerificationConfig {
            scratch_root: root.join("scratch"),
            verification_frequency_seconds: 86_400,
            drill_frequency_seconds: 604_800,
            sample_size: 8,
            scratch_byte_budget: 256 * MIB,
            max_concurrent: 1,
            per_drill_timeout_seconds: 60,
            manifest_signing_seed: SecretString::from(hex(&SEED)),
            trusted_manifest_public_keys: BTreeMap::from([(key.key_id, hex(&key.public_key))]),
        });
        Self {
            fixture: TestDatabase::create().await.expect("a disposable database"),
            root,
            config,
        }
    }

    fn with_replica(mut self, s3: &S3Fixture) -> Self {
        self.config.replicas = Some(ReplicasConfig {
            targets: BTreeMap::from([("primary".to_owned(), replica(s3.endpoint()))]),
        });
        self
    }

    /// Creates a repository at the provider with one commit for each number.
    fn repository(&self, name: &str, commits: u32) -> PathBuf {
        let source = self.root.join(format!("provider/po4yka/{name}.git"));
        std::fs::create_dir_all(&source).expect("the source directory");
        git(&["init", "-q", "--initial-branch=main"], &source);
        for number in 0..commits {
            commit(&source, &format!("file-{number}"));
        }
        source
    }

    async fn deliver(&self, name: &str, change: impl FnOnce(&mut ValidatedDelivery)) -> Uuid {
        let mut policy = policy(name);
        change(&mut policy);
        let target = self
            .fixture
            .database
            .ingest_delivery("github", name, "test", Uuid::now_v7(), &policy)
            .await
            .expect("the delivery is stored");
        self.fixture
            .database
            .ensure_target_work(target, false)
            .await
            .expect("the work is planned");
        target
    }

    fn start(&self) -> Running {
        let settings = WorkerSettings::from_config(&self.config)
            .expect("a complete configuration")
            .for_test(
                format!("file://{}/provider", self.root.display()),
                Duration::from_millis(50),
                Duration::from_secs(10),
            );
        let state = RuntimeState::new();
        let task = worker::start(
            self.fixture.database.clone(),
            settings,
            &state,
            Duration::from_secs(20),
        );
        Running { state, task }
    }

    async fn state(&self, target: Uuid) -> (String, Option<String>) {
        sqlx::query_as("select status, degraded_reason from git_vault.targets where target_id = $1")
            .bind(target)
            .fetch_one(self.fixture.pool())
            .await
            .expect("the target row")
    }

    /// Waits until the target has this state, and shows the stored work when it never comes.
    async fn wait_for(&self, target: Uuid, status: &str, reason: Option<&str>) {
        let started = Instant::now();
        loop {
            let state = self.state(target).await;
            if state.0 == status && state.1.as_deref() == reason {
                return;
            }
            if started.elapsed() > Duration::from_secs(60) {
                let work: Vec<(String, i32, Option<String>)> = sqlx::query_as(
                    "select task, consecutive_failures, failure_class
                     from git_vault.target_work where target_id = $1 order by task",
                )
                .bind(target)
                .fetch_all(self.fixture.pool())
                .await
                .expect("the work rows");
                panic!("the target is {state:?}, not {status} {reason:?}: {work:?}");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn count(&self, sql: &'static str, target: Uuid) -> i64 {
        sqlx::query_scalar(sql)
            .bind(target)
            .fetch_one(self.fixture.pool())
            .await
            .expect("the count")
    }

    /// Makes a task due now and waits until it ended once more.
    async fn run_again(&self, target: Uuid, task: WorkTask) {
        let before: String = sqlx::query_scalar("select now()::text")
            .fetch_one(self.fixture.pool())
            .await
            .expect("the clock");
        self.fixture
            .database
            .bring_forward(target, task)
            .await
            .expect("the task is due");
        let started = Instant::now();
        loop {
            let ended: bool = sqlx::query_scalar(
                "select lease_owner is null and last_started_at > $3::timestamptz
                 from git_vault.target_work where target_id = $1 and task = $2",
            )
            .bind(target)
            .bind(task.as_str())
            .bind(&before)
            .fetch_optional(self.fixture.pool())
            .await
            .expect("the work row")
            .unwrap_or(false);
            if ended {
                return;
            }
            assert!(started.elapsed() < Duration::from_secs(60), "the task ends");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn finish(self) {
        let _ignored = std::fs::remove_dir_all(&self.root);
        self.fixture.cleanup().await.expect("cleanup");
    }
}

fn policy(name: &str) -> ValidatedDelivery {
    ValidatedDelivery {
        preservation_level: "git_mirror".to_owned(),
        pinned: Some(false),
        include_wiki: Some(false),
        include_releases: Some(false),
        include_issues: Some(false),
        correlation_id: "policy:1".to_owned(),
        policy_revision: Some(1),
        repository: RepositoryFacts {
            source: Some(RepositorySource {
                owner: "po4yka".to_owned(),
                name: name.to_owned(),
            }),
            cadence: Cadence::Weekly,
            size_hint_bytes: Some(4096),
            user_ids: Vec::new(),
        },
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        write!(text, "{byte:02x}").expect("a string takes every write");
        text
    })
}

fn replica(endpoint: &str) -> ReplicaTargetConfig {
    ReplicaTargetConfig {
        endpoint: url::Url::parse(endpoint).expect("the fixture endpoint"),
        bucket: "vault-fixtures".to_owned(),
        region: "fixture-1".to_owned(),
        key_prefix: "worker".to_owned(),
        enabled: true,
        required: true,
        access_key: SecretString::from("fixture-access"),
        secret_access_key: SecretString::from("fixture-secret"),
        session_token: None,
        connect_timeout_seconds: 2,
        request_timeout_seconds: 10,
        attempt_timeout_seconds: 5,
        max_object_bytes: 64 * MIB,
        max_backlog_items: 8,
        max_backlog_bytes: 128 * MIB,
        max_concurrent: 2,
    }
}

fn git_binary() -> PathBuf {
    PathBuf::from("/usr/bin/git")
}

fn git(args: &[&str], cwd: &Path) {
    let output = std::process::Command::new(git_binary())
        .args(["-c", "user.name=Fixture", "-c"])
        .arg("user.email=fixture@ratatoskr.invalid")
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("the fixture Git starts");
    assert!(
        output.status.success(),
        "fixture Git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn commit(source: &Path, file: &str) {
    std::fs::write(source.join(file), file).expect("the fixture file");
    git(&["add", "."], source);
    git(&["commit", "-q", "-m", file], source);
}

const SNAPSHOTS: &str = "select count(*) from git_vault.snapshots where target_id = $1";

const PASSED_DRILLS: &str = "select count(*) from git_vault.restore_drills
     join git_vault.snapshots using (snapshot_id)
     where target_id = $1 and outcome = 'passed'";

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
