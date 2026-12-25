//! A worker with a real database, real Git repositories and a local S3 double.

#[path = "../../../../crates/blobstore/tests/support/mod.rs"]
#[allow(dead_code, reason = "each test binary uses a part of the double")]
pub(crate) mod s3_support;

use std::collections::BTreeMap;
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
use ratatoskr_vault_persistence::WorkTask;
use ratatoskr_vault_persistence::test_support::TestDatabase;
use s3_support::S3Fixture;
use secrecy::SecretString;
use tokio::task::JoinHandle;
use uuid::Uuid;

pub(crate) const SEED: [u8; 32] = [7; 32];
pub(crate) const MIB: u64 = 1024 * 1024;

/// One test: a database, a directory, and local repositories in the place of the provider.
pub(crate) struct Bench {
    pub(crate) fixture: TestDatabase,
    pub(crate) root: PathBuf,
    pub(crate) config: VaultConfig,
}

/// A running worker.
pub(crate) struct Running {
    pub(crate) state: RuntimeState,
    pub(crate) task: JoinHandle<()>,
}

impl Running {
    pub(crate) async fn stop(self) {
        self.state.stop().cancel();
        tokio::time::timeout(Duration::from_secs(30), self.task)
            .await
            .expect("the worker stops")
            .expect("the worker does not panic");
    }
}

impl Bench {
    pub(crate) async fn new() -> Self {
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
            min_free_bytes: 0,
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

    pub(crate) fn with_replica(mut self, s3: &S3Fixture) -> Self {
        self.config.replicas = Some(ReplicasConfig {
            targets: BTreeMap::from([("primary".to_owned(), replica(s3.endpoint()))]),
        });
        self
    }

    /// Creates a repository at the provider with one commit for each number.
    pub(crate) fn repository(&self, name: &str, commits: u32) -> PathBuf {
        let source = self.root.join(format!("provider/po4yka/{name}.git"));
        std::fs::create_dir_all(&source).expect("the source directory");
        git(&["init", "-q", "--initial-branch=main"], &source);
        for number in 0..commits {
            commit(&source, &format!("file-{number}"));
        }
        source
    }

    pub(crate) async fn deliver(
        &self,
        name: &str,
        change: impl FnOnce(&mut ValidatedDelivery),
    ) -> Uuid {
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

    pub(crate) fn start(&self) -> Running {
        let settings = WorkerSettings::from_config(
            &self.config,
            PathBuf::from(env!("CARGO_BIN_EXE_ratatoskr-vault")),
        )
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

    pub(crate) async fn state(&self, target: Uuid) -> (String, Option<String>) {
        sqlx::query_as("select status, degraded_reason from git_vault.targets where target_id = $1")
            .bind(target)
            .fetch_one(self.fixture.pool())
            .await
            .expect("the target row")
    }

    /// Waits until the target has this state, and shows the stored work when it never comes.
    pub(crate) async fn wait_for(&self, target: Uuid, status: &str, reason: Option<&str>) {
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

    pub(crate) async fn count(&self, sql: &'static str, target: Uuid) -> i64 {
        sqlx::query_scalar(sql)
            .bind(target)
            .fetch_one(self.fixture.pool())
            .await
            .expect("the count")
    }

    /// Makes a task due now and waits until it ended once more. A run that is on its way does not
    /// count, so this waits for its end first.
    pub(crate) async fn run_again(&self, target: Uuid, task: WorkTask) {
        let started = Instant::now();
        let mut before: Option<String> = None;
        loop {
            assert!(started.elapsed() < Duration::from_secs(60), "the task ends");
            if before.is_none() {
                before = sqlx::query_scalar(
                    "update git_vault.target_work set due_at = least(due_at, now())
                     where target_id = $1 and task = $2 and lease_owner is null
                     returning now()::text",
                )
                .bind(target)
                .bind(task.as_str())
                .fetch_optional(self.fixture.pool())
                .await
                .expect("the task is due");
            }
            let ended: bool = sqlx::query_scalar(
                "select coalesce(lease_owner is null and last_started_at > $3::timestamptz, false)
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
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub(crate) async fn finish(self) {
        let _ignored = std::fs::remove_dir_all(&self.root);
        self.fixture.cleanup().await.expect("cleanup");
    }
}

pub(crate) fn policy(name: &str) -> ValidatedDelivery {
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

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        write!(text, "{byte:02x}").expect("a string takes every write");
        text
    })
}

pub(crate) fn replica(endpoint: &str) -> ReplicaTargetConfig {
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

pub(crate) fn git_binary() -> PathBuf {
    PathBuf::from("/usr/bin/git")
}

pub(crate) fn git(args: &[&str], cwd: &Path) {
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

pub(crate) fn commit(source: &Path, file: &str) {
    std::fs::write(source.join(file), file).expect("the fixture file");
    git(&["add", "."], source);
    git(&["commit", "-q", "-m", file], source);
}

pub(crate) const SNAPSHOTS: &str = "select count(*) from git_vault.snapshots where target_id = $1";

pub(crate) const PASSED_DRILLS: &str = "select count(*) from git_vault.restore_drills
     join git_vault.snapshots using (snapshot_id)
     where target_id = $1 and outcome = 'passed'";
