//! The read routes that Edge proxies under `/v1/vault`.
//!
//! The examples in `docs/examples/read-routes/` are compared with what the real handlers answer.
//! `VAULT_UPDATE_EXAMPLES=1` writes them again after a deliberate change.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::disallowed_methods,
    reason = "assertions in a test binary"
)]

use std::collections::BTreeSet;
use std::path::PathBuf;

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use ratatoskr_error_contracts::ErrorEnvelope;
use ratatoskr_vault::read_api::{Budgets, router};
use ratatoskr_vault_core::delivery::{
    Cadence, RepositoryFacts, RepositorySource, ValidatedDelivery,
};
use ratatoskr_vault_persistence::test_support::TestDatabase;
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

const OWNER: Uuid = Uuid::from_u128(0x018f_0000_0000_7000_8000_0000_0000_00d1);
const OTHER: Uuid = Uuid::from_u128(0x018f_0000_0000_7000_8000_0000_0000_00d2);

/// Only the space of the mirrors is configured.
const BUDGETS: Budgets = Budgets {
    mirror_bytes: Some(1_000_000),
    snapshot_bytes: None,
};

/// An id that is the same in every run, so that an example is too.
fn id(number: u128) -> Uuid {
    Uuid::from_u128(0x018f_0000_0000_7000_8000_0000_0000_0000 + number)
}

struct Vault(TestDatabase);

impl Vault {
    async fn new() -> Self {
        Self(TestDatabase::create().await.expect("a database"))
    }

    async fn sql(&self, statement: &'static str, ids: &[Uuid]) {
        let mut query = sqlx::query(statement);
        for id in ids {
            query = query.bind(id);
        }
        query.execute(self.0.pool()).await.expect("the fixture row");
    }

    /// Delivers a policy for the repository `number`, which entered `number` minutes after noon.
    async fn repository(&self, number: u128, revision: u64, users: &[Uuid]) -> Uuid {
        let policy = ValidatedDelivery {
            preservation_level: "git_mirror".to_owned(),
            pinned: Some(false),
            include_wiki: Some(true),
            include_releases: Some(false),
            include_issues: Some(false),
            correlation_id: format!("policy:{revision}"),
            policy_revision: Some(revision),
            repository: RepositoryFacts {
                source: Some(RepositorySource {
                    owner: "acme".to_owned(),
                    name: format!("widget-{number}"),
                }),
                cadence: Cadence::Daily,
                size_hint_bytes: None,
                user_ids: users.to_vec(),
            },
        };
        let reference = format!("repository:{}", id(number));
        self.0
            .database
            .ingest_delivery("github", &reference, "test", Uuid::now_v7(), &policy)
            .await
            .expect("the delivery is stored")
    }

    /// A target with fixed ids, so that the answer about it can be an example.
    async fn target(&self, number: u128, kind: &'static str, users: &[Uuid]) -> Uuid {
        let target = id(0x100 + number);
        sqlx::query(
            "insert into git_vault.targets
                 (target_id, provider, external_repository_id, target_kind, parent_target_id,
                  status, degraded_reason, created_at, updated_at)
             select $1, 'github', $2, $3, case when $3 = 'wiki' then $4 end,
                    case when $3 = 'wiki' then 'degraded' else 'healthy' end,
                    case when $3 = 'wiki' then 'vault.remote.unavailable' end, at, at
             from (select timestamptz '2026-06-01T12:00:00Z' + $5 * interval '1 minute' as at) x",
        )
        .bind(target)
        .bind(format!("repository:{}", id(1)))
        .bind(kind)
        .bind(id(0x101))
        .bind(i32::try_from(number).expect("a small number"))
        .execute(self.0.pool())
        .await
        .expect("the target");
        if kind == "repository" {
            for (level, revision) in [("metadata_only", 1_i64), ("git_mirror", 2)] {
                sqlx::query(
                    "insert into git_vault.desired_state_revisions
                         (revision_id, target_id, policy_revision, preservation_level, include_wiki,
                          correlation_id, repository_owner, repository_name, received_at)
                     values ($1, $2, $3, $4, true, 'policy', 'acme', 'widget-1', now())",
                )
                .bind(Uuid::now_v7())
                .bind(target)
                .bind(revision)
                .bind(level)
                .execute(self.0.pool())
                .await
                .expect("the revision");
            }
        }
        for user in users {
            self.sql(
                "insert into git_vault.target_users (target_id, user_id) values ($1, $2)",
                &[target, *user],
            )
            .await;
        }
        target
    }

    /// A mirror with two snapshots. The older one is checked, copied and restored, the newer one
    /// is built only.
    async fn evidence(&self, target: Uuid) {
        self.sql(
            "with mirror as (
                 insert into git_vault.mirrors
                     (mirror_id, target_id, status, storage_path, bytes_on_disk, last_fetch_at,
                      created_at, updated_at)
                 values ($1, $1, 'ready', 'mirrors/aa/' || $1 || '.git', 5000,
                         '2026-06-03T08:00:00.5Z', '2026-06-01T12:05:00Z', '2026-06-03T08:00:00Z')
             ), run as (
                 insert into git_vault.mirror_lifecycle_runs
                     (run_id, target_id, operation, outcome, created_at)
                 values ($1, $1, 'fetch', 'succeeded', '2026-06-02T08:00:00Z')
             )
             insert into git_vault.snapshots
                 (snapshot_id, target_id, mirror_id, mirror_lifecycle_run_id, format, status,
                  refs_hash, created_at)
             select snapshot_id, $1, $1, $1, 'git_bundle', status, decode(repeat('5', 64), 'hex'), at
             from (values ($2, 'restorable', timestamptz '2026-06-02T08:01:00Z'),
                          ($3, 'built', timestamptz '2026-06-03T08:01:00Z')) v (snapshot_id, status, at)",
            &[target, id(0x201), id(0x202)],
        )
        .await;
        self.sql(
            "insert into git_vault.snapshot_artifacts
                 (artifact_id, snapshot_id, kind, sha256_hash, blob_owner, digest_algorithm,
                  media_type, size_bytes, created_at)
             select artifact_id, snapshot_id, kind, decode(repeat(digit, 64), 'hex'),
                    'ratatoskr-vault', 'sha256', 'application/octet-stream', size, now()
             from (values ($1, $3, 'git_bundle', '1', 4096), ($2, $3, 'manifest', '2', 100),
                          ($4, $5, 'git_bundle', '3', 9000), ($6, $5, 'manifest', '4', 100))
                  v (artifact_id, snapshot_id, kind, digit, size)",
            &[
                id(0x301),
                id(0x302),
                id(0x201),
                id(0x303),
                id(0x202),
                id(0x304),
            ],
        )
        .await;
        self.sql(
            "insert into git_vault.integrity_checks
                 (check_id, snapshot_id, manifest_hash, outcome, failure_class, duration_millis,
                  stages, checked_artifacts, expected_ref_count, expected_refs_hash, started_at,
                  finished_at)
             select check_id, $1, decode(repeat('2', 64), 'hex'), outcome, failure, 5, '[]', '[]', 3,
                    decode(repeat('5', 64), 'hex'), at, at
             from (values ($2, 'failed', 'hash_mismatch', timestamptz '2026-06-02T08:02:00Z'),
                          ($3, 'passed', null, timestamptz '2026-06-02T08:03:00Z'))
                  v (check_id, outcome, failure, at)",
            &[id(0x201), id(0x401), id(0x402)],
        )
        .await;
    }

    /// The S3 storage, and the artifacts of the older snapshot in it.
    async fn copy(&self, artifacts: &[Uuid]) {
        self.sql(
            "insert into git_vault.replica_targets
                 (replica_target_id, name, endpoint_origin, bucket, key_prefix, required, enabled,
                  first_seen_at, last_seen_at)
             values ($1, 'offsite', 'https://s3.example.invalid', 'secret-bucket', 'archive', true,
                     true, now(), now())
             on conflict do nothing",
            &[id(0x501)],
        )
        .await;
        for artifact in artifacts {
            self.sql(
                "with attempt as (
                     insert into git_vault.replication_attempts
                         (attempt_id, artifact_id, replica_target_id, outcome, lease_owner,
                          lease_expires_at, remote_hash, remote_size_bytes, started_at, finished_at)
                     values ($1, $1, $2, 'succeeded', $1, now(), decode(repeat('1', 64), 'hex'), 1,
                             now(), now())
                 )
                 insert into git_vault.replica_placements
                     (placement_id, artifact_id, replica_target_id, object_key, sha256_hash,
                      size_bytes, first_placed_at, last_verified_at, last_attempt_id)
                 values ($1, $1, $2, 'archive/sha256/11/' || repeat('1', 64),
                         decode(repeat('1', 64), 'hex'), 1, '2026-06-02T08:10:00Z',
                         '2026-06-09T08:10:00Z', $1)",
                &[*artifact, id(0x501)],
            )
            .await;
        }
    }

    /// A drill of `snapshot` that ended `number` hours after 9 o'clock.
    async fn drill(&self, number: u128, snapshot: Uuid, failure: Option<&str>) {
        sqlx::query(
            "insert into git_vault.restore_drills
                 (drill_id, snapshot_id, manifest_hash, source_kind, outcome, failure_class,
                  refs_matched, duration_millis, stages, expected_ref_count, observed_ref_count,
                  expected_refs_hash, observed_refs_hash, network_disabled, live_mirror_accessed,
                  started_at, finished_at)
             select $1, $2, digest, 'local', case when $3::text is null then 'passed' else 'failed' end,
                    $3, $3 is null, 60000, '[]', 3, case when $3 is null then 3 else 2 end, digest,
                    digest, true, false, at, at + interval '1 minute'
             from (select decode(repeat('5', 64), 'hex') as digest,
                          timestamptz '2026-06-02T09:00:00Z' + $4 * interval '1 hour' as at) x",
        )
        .bind(id(0x600 + number))
        .bind(snapshot)
        .bind(failure)
        .bind(i32::try_from(number).expect("a small number"))
        .execute(self.0.pool())
        .await
        .expect("the drill");
    }

    /// One mirror with every kind of evidence, its wiki, and two drills.
    async fn example() -> Self {
        let vault = Self::new().await;
        let target = vault.target(1, "repository", &[OWNER]).await;
        vault.target(2, "wiki", &[]).await;
        vault.evidence(target).await;
        vault.copy(&[id(0x301), id(0x302)]).await;
        vault.drill(1, id(0x201), Some("ref_mismatch")).await;
        vault.drill(2, id(0x201), None).await;
        // An operator released the first pin.
        vault
            .sql(
                "insert into git_vault.snapshot_pins
                     (pin_id, snapshot_id, source, source_reference, correlation_id, pinned_at,
                      revoked_at, revocation_correlation_id)
                 values ($1, $3, 'operator', 'case 7', $1, '2026-06-02T09:00:00Z',
                         '2026-06-02T10:00:00Z', $1),
                        ($2, $3, 'replaced_history', 'case 7', $1, '2026-06-02T11:00:00Z',
                         null, null)",
                &[id(0x701), id(0x702), id(0x201)],
            )
            .await;
        vault
    }

    async fn request(&self, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let answer = router(self.0.database.clone(), BUDGETS)
            .oneshot(request)
            .await
            .expect("the router answers");
        let (head, body) = answer.into_parts();
        let body = to_bytes(body, 1 << 20).await.expect("a small body");
        (head.status, head.headers, body.to_vec())
    }

    async fn get(&self, user: Uuid, path: &str) -> (StatusCode, Value) {
        let request = Request::get(format!("/v1/vault{path}"))
            .header("x-ratatoskr-user-id", user.to_string())
            .body(Body::empty())
            .expect("a request");
        let (status, headers, body) = self.request(request).await;
        assert_eq!(headers["cache-control"], "no-store", "{path}");
        let body = serde_json::from_slice(&body).expect("a JSON answer");
        (status, body)
    }

    async fn refused(&self, user: Uuid, path: &str, status: StatusCode, code: &str) {
        let (got, body) = self.get(user, path).await;
        assert_eq!(got, status, "{path}: {body}");
        assert_eq!(body["code"], code, "{path}");
        serde_json::from_value::<ErrorEnvelope>(body).expect("a contract envelope");
    }

    /// Every id of a list, read with pages of `limit`.
    async fn walk(&self, list: &str, limit: usize, member: &str) -> Vec<Value> {
        let mut seen = Vec::new();
        let mut cursor = String::new();
        loop {
            let (status, page) = self
                .get(OWNER, &format!("/{list}?limit={limit}{cursor}"))
                .await;
            assert_eq!(status, StatusCode::OK, "{page}");
            let items = page["items"].as_array().expect("items");
            assert!(items.len() <= limit);
            seen.extend(items.iter().map(|item| item[member].clone()));
            let Some(next) = page["next_cursor"].as_str() else {
                return seen;
            };
            cursor = format!("&cursor={next}");
        }
    }
}

fn compare_with_example(name: &str, answer: &Value) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/examples/read-routes")
        .join(name);
    let text = format!("{answer:#}\n");
    if std::env::var_os("VAULT_UPDATE_EXAMPLES").is_some() {
        std::fs::write(&path, &text).expect("the example is written");
    }
    let example = std::fs::read_to_string(&path).expect("the example exists");
    assert_eq!(text, example, "{name}");
}

#[tokio::test]
async fn each_route_answers_like_its_example() {
    let vault = Vault::example().await;
    for (path, example) in [
        ("/mirrors".to_owned(), "mirrors.json"),
        (format!("/mirrors/{}", id(0x101)), "mirror.json"),
        (
            format!("/mirrors/{}/snapshots", id(0x101)),
            "snapshots.json",
        ),
        ("/overview".to_owned(), "overview.json"),
        ("/drills".to_owned(), "drills.json"),
    ] {
        let (status, answer) = vault.get(OWNER, &path).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        compare_with_example(example, &answer);
        let text = answer.to_string();
        for secret in [
            "mirrors/aa",
            "secret-bucket",
            "s3.example",
            "sha256",
            "5555",
            "00d1",
            "case 7",
        ] {
            assert!(!text.contains(secret), "{example} names {secret}");
        }
    }
}

/// The states of the evidence that an example with everything does not show.
#[tokio::test]
async fn a_mirror_names_only_evidence_that_exists() {
    let vault = Vault::new().await;
    let target = vault.target(1, "repository", &[OWNER]).await;
    let path = format!("/mirrors/{target}");
    let (_status, mirror) = vault.get(OWNER, &path).await;
    for member in [
        "size_bytes",
        "last_fetch_at",
        "last_snapshot",
        "last_check",
        "last_verified_snapshot",
        "last_copy",
        "last_drill",
    ] {
        assert_eq!(mirror[member], Value::Null, "{member}");
    }

    vault.evidence(target).await;
    vault.copy(&[id(0x301)]).await;
    let (_status, mirror) = vault.get(OWNER, &path).await;
    assert_eq!(
        mirror["last_copy"],
        Value::Null,
        "the manifest is not there"
    );

    vault.copy(&[id(0x302), id(0x303), id(0x304)]).await;
    let (_status, mirror) = vault.get(OWNER, &path).await;
    assert_eq!(mirror["last_copy"]["snapshot_id"], json!(id(0x202)));
    assert_eq!(
        mirror["last_verified_snapshot"]["snapshot_id"],
        json!(id(0x201)),
        "nobody checked the newer snapshot"
    );

    vault
        .sql(
            "update git_vault.snapshots set status = 'expired' where target_id = $1",
            &[target],
        )
        .await;
    let (_status, mirror) = vault.get(OWNER, &path).await;
    for member in ["last_snapshot", "last_verified_snapshot", "last_copy"] {
        assert_eq!(
            mirror[member],
            Value::Null,
            "the bytes of {member} are gone"
        );
    }
    let (_status, snapshots) = vault.get(OWNER, &format!("{path}/snapshots")).await;
    assert_eq!(snapshots["items"], json!([]));
}

#[tokio::test]
async fn a_user_sees_nothing_of_another_user() {
    let vault = Vault::example().await;
    let hidden = vault.repository(9, 1, &[]).await;
    for list in ["/mirrors", "/drills"] {
        let (status, page) = vault.get(OTHER, list).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page, json!({"items": [], "next_cursor": null}), "{list}");
    }
    // Another user's repository, its wiki, and one without a user give the answer of a missing one.
    for mirror in [id(0x101), id(0x102), hidden, Uuid::now_v7()] {
        for path in [
            format!("/mirrors/{mirror}"),
            format!("/mirrors/{mirror}/snapshots"),
        ] {
            let missing = "vault.mirror.not_found";
            vault
                .refused(OTHER, &path, StatusCode::NOT_FOUND, missing)
                .await;
        }
    }
    let (_status, overview) = vault.get(OTHER, "/overview").await;
    assert_eq!(overview["states"]["healthy"], 0);
    assert_eq!(overview["mirrors"], 0);

    // The next policy decides: OTHER joins, then OWNER leaves.
    let shared = vault.repository(10, 1, &[OWNER, OTHER]).await;
    let path = format!("/mirrors/{shared}");
    assert_eq!(vault.get(OTHER, &path).await.0, StatusCode::OK);
    vault.repository(10, 2, &[OTHER]).await;
    vault
        .refused(
            OWNER,
            &path,
            StatusCode::NOT_FOUND,
            "vault.mirror.not_found",
        )
        .await;
}

#[tokio::test]
async fn a_walk_visits_every_row_once() {
    let vault = Vault::new().await;
    // Rows of one policy have one time, so only the id tells them apart.
    for number in 2..=8 {
        let target = vault.repository(number, 1, &[OWNER]).await;
        vault
            .sql(
                "update git_vault.targets set created_at = '2026-06-01T12:00:00.123456Z',
                        updated_at = '2026-06-01T12:00:00.123456Z' where target_id = $1",
                &[target],
            )
            .await;
    }
    let target = vault.target(1, "repository", &[OWNER]).await;
    vault.evidence(target).await;
    for number in 1..=5 {
        vault.drill(number, id(0x201), None).await;
    }

    for limit in [1, 2, 3, 8, 100] {
        let mirrors = vault.walk("mirrors", limit, "full_name").await;
        assert_eq!(mirrors.len(), 8, "limit {limit}");
        let distinct: BTreeSet<_> = mirrors.iter().filter_map(Value::as_str).collect();
        assert_eq!(distinct.len(), 8, "limit {limit}");
        let snapshots = format!("mirrors/{target}/snapshots");
        assert_eq!(
            vault.walk(&snapshots, limit, "snapshot_id").await,
            [json!(id(0x202)), json!(id(0x201))],
            "limit {limit}"
        );
        let drills = vault.walk("drills", limit, "drill_id").await;
        let newest_first: Vec<_> = (1..=5).rev().map(|n| json!(id(0x600 + n))).collect();
        assert_eq!(drills, newest_first, "limit {limit}");
    }
}

#[tokio::test]
async fn the_page_has_25_rows_without_a_limit() {
    let vault = Vault::new().await;
    for number in 1..=26 {
        vault.repository(number, 1, &[OWNER]).await;
    }
    let (_status, page) = vault.get(OWNER, "/mirrors").await;
    assert_eq!(page["items"].as_array().expect("items").len(), 25);
    assert_ne!(page["next_cursor"], Value::Null);
}

#[tokio::test]
async fn a_request_outside_the_rules_is_refused() {
    let vault = Vault::example().await;
    let (_status, page) = vault.get(OWNER, "/mirrors?limit=1").await;
    let mirrors = page["next_cursor"].as_str().expect("a cursor").to_owned();
    let bad = "vault.request.invalid";
    for query in [
        "limit=0",
        "limit=101",
        "limit=%2B5",
        "limit=",
        "limit=5&limit=5",
        "cursor=",
        "cursor=nonsense",
        "user=1",
        "limit=%FF",
        // The year 292278, which the database cannot represent.
        "cursor=6d7fffffffffffffff.018f0000000070008000000000000101",
        &format!("cursor={mirrors}0"),
        &format!("cursor={}", mirrors.to_uppercase()),
    ] {
        let path = format!("/mirrors?{query}");
        vault
            .refused(OWNER, &path, StatusCode::BAD_REQUEST, bad)
            .await;
    }
    for path in [
        format!("/drills?cursor={mirrors}"),
        "/mirrors/not-an-id".to_owned(),
        format!("/mirrors/{}?limit=1", id(0x101)),
        format!("/mirrors/{}/snapshots?cursor={mirrors}", id(0x101)),
        "/mirrors/not-an-id/snapshots".to_owned(),
        "/overview?limit=1".to_owned(),
    ] {
        vault
            .refused(OWNER, &path, StatusCode::BAD_REQUEST, bad)
            .await;
    }
    for path in ["", "/", "/mirrors/", "/pins", "/health/live"] {
        vault
            .refused(OWNER, path, StatusCode::NOT_FOUND, "vault.route.not_found")
            .await;
    }
}

#[tokio::test]
async fn a_request_names_exactly_one_user_and_only_reads() {
    let vault = Vault::example().await;
    let owner = OWNER.to_string();
    for users in [vec![], vec!["nobody"], vec![""], vec![&owner, &owner]] {
        let mut request = Request::get("/v1/vault/mirrors");
        for user in &users {
            request = request.header("x-ratatoskr-user-id", *user);
        }
        let request = request.body(Body::empty()).expect("a request");
        let (status, headers, body) = vault.request(request).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{users:?}");
        assert_eq!(headers["cache-control"], "no-store");
        let envelope: Value = serde_json::from_slice(&body).expect("an envelope");
        assert_eq!(envelope["code"], "vault.request.unauthenticated");
    }
    for method in ["POST", "DELETE", "PUT", "PATCH"] {
        let request = Request::builder()
            .method(method)
            .uri("/v1/vault/mirrors")
            .header("x-ratatoskr-user-id", &owner)
            .body(Body::empty())
            .expect("a request");
        let (status, headers, body) = vault.request(request).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(headers["cache-control"], "no-store");
        let envelope: Value = serde_json::from_slice(&body).expect("an envelope");
        assert_eq!(envelope["code"], "vault.request.method_not_allowed");
    }
}

#[tokio::test]
async fn a_database_that_is_gone_is_a_fixed_sentence() {
    let vault = Vault::example().await;
    vault.0.database.close().await;
    let (status, body) = vault.get(OWNER, "/mirrors").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["code"], "vault.archive.unavailable");
    assert_eq!(body["retryable"], true);
    assert_eq!(body["message"], "Vault cannot answer now.");
}
