//! The Vault NATS identity against a broker that enforces it: `deploy/nats/identity.conf` is the
//! VAULT stanza of XR-021 CONTRACTS.md section S03, and a real authorization-enabled
//! `nats-server` built from that file lets the Vault identity fetch and acknowledge a policy
//! command and publish its acknowledgement, and refuses everything else.
//!
//! Two tests use the broker. The first drives the identity with plain client calls and proves
//! the two refusals. The second starts the shipped lane (`policy_bus::start`: the real connection
//! code, the pull consumer stream and the relay's publish with headers) under the same identity.
//!
//! A denied publish is invisible to the client (the server only logs a `Publish Violation`), so
//! each refusal is observed twice: as the missing acknowledgement or response, and as the line in
//! the server log.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "assertions in a test binary"
)]

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_nats::jetstream::{self, consumer};
use ratatoskr_event_envelope::CommandEnvelope;
use ratatoskr_identifiers::WireTimestamp;
use ratatoskr_vault::policy_bus::{
    self, ACKNOWLEDGEMENT_SUBJECT, COMMANDS_STREAM, DURABLE, EVENTS_STREAM,
};
use ratatoskr_vault::test_support::authorized::{Authorized, connect, connect_vault, fragment};
use ratatoskr_vault::test_support::{
    Broker, command_bytes, provision_topology, publish_command, wait_for_acknowledgements,
    wait_until_settled,
};
use ratatoskr_vault_core::config::BusConfig;
use ratatoskr_vault_core::policy_feed::{PolicyDecision, acknowledgement_envelope};
use ratatoskr_vault_http::{CheckName, CheckState, RuntimeState};
use ratatoskr_vault_persistence::test_support::TestDatabase;
use uuid::Uuid;

const REPO_A: &str = "repository:018f0000-0000-7000-8000-000000000501";

/// How long a refused request may take to be declared refused.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

/// The VAULT stanza of `platform/deploy/nats/ratatoskr.conf` (S03), as the equality check of the
/// workspace compares it: comments, whitespace and the nkey token ignored.
const EXPECTED_STANZA: &str = r#"
{
    nkey: UREPLACE_ME_WITH_THE_PUBLIC_NKEY_OF_RATATOSKR_VAULT_XXXXXXXX
    permissions: {
        publish: {
            allow: [
                "evt.vault.backup_policy.acknowledged.v1",
                "evt.platform.notification.raised.v1",
                "$JS.API.CONSUMER.INFO.ratatoskr_commands.ratatoskr_vault_backup_policy",
                "$JS.API.CONSUMER.MSG.NEXT.ratatoskr_commands.ratatoskr_vault_backup_policy",
                "$JS.ACK.ratatoskr_commands.ratatoskr_vault_backup_policy.>",
            ]
        }
        subscribe: { allow: ["_INBOX_vault.>"] }
    }
}
"#;

/// Drops comment lines and trailing comments, blanks the nkey token, and removes whitespace.
fn normalise(text: &str) -> String {
    text.lines()
        .map(|line| line.split('#').next().unwrap_or_default().trim())
        .map(|line| {
            if line.starts_with("nkey:") {
                "nkey:TOKEN"
            } else {
                line
            }
        })
        .collect::<String>()
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect()
}

/// The fragment equals the VAULT stanza of S03, so the deployed ACL and this file cannot drift.
#[test]
fn the_fragment_is_the_vault_stanza_of_the_reviewed_acl() {
    assert_eq!(normalise(&fragment()), normalise(EXPECTED_STANZA));
}

/// Polls the server log until it contains `needle`.
async fn log_shows(broker: &Broker, needle: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if broker.log_text().contains(needle) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

/// The Vault identity fetches and acknowledges a policy command and publishes its acknowledgement
/// through a broker that enforces the fragment; any other `evt.*` publish and `CONSUMER.INFO` on a
/// foreign durable are refused.
#[tokio::test]
async fn the_vault_identity_does_its_job_and_nothing_else() {
    let Authorized {
        broker,
        directory,
        admin_seed,
        vault_seed,
        ..
    } = Authorized::shipped(Path::new(env!("CARGO_TARGET_TMPDIR")));

    // Edge's side: provision the topology and publish the command.
    let admin_client = connect(&broker.url(), &admin_seed, REQUEST_TIMEOUT).await;
    let admin = provision_topology(&admin_client).await.expect("topology");
    let command = command_bytes(Uuid::now_v7(), 1, &[REPO_A]).expect("a command");
    let sequence = publish_command(&admin, command.clone(), "authorized-test")
        .await
        .expect("the command is stored");
    let answer = acknowledgement_envelope(
        &CommandEnvelope::from_json(&command).expect("the command parses"),
        Uuid::now_v7(),
        WireTimestamp::parse("2026-08-20T09:00:05Z").expect("a canonical timestamp"),
        &PolicyDecision::for_version(1, 0),
    )
    .expect("an acknowledgement")
    .to_canonical_json()
    .expect("its canonical form");

    // Vault's side, with only the fragment's permissions.
    let vault_client = connect_vault(&broker.url(), &vault_seed, REQUEST_TIMEOUT).await;
    let context = jetstream::context::ContextBuilder::new()
        .timeout(REQUEST_TIMEOUT)
        .build(vault_client.clone());
    let durable: consumer::PullConsumer = context
        .get_consumer_from_stream(DURABLE, COMMANDS_STREAM)
        .await
        .expect("CONSUMER.INFO on its own durable is allowed");
    let mut messages = durable
        .fetch()
        .max_messages(1)
        .expires(Duration::from_secs(5))
        .messages()
        .await
        .expect("CONSUMER.MSG.NEXT on its own durable is allowed");
    let message = futures_util::StreamExt::next(&mut messages)
        .await
        .expect("a command is delivered")
        .expect("the delivery is well formed");
    message
        .double_ack()
        .await
        .expect("$JS.ACK on its own durable is allowed");
    context
        .publish(ACKNOWLEDGEMENT_SUBJECT, answer.into())
        .await
        .expect("the acknowledgement subject is publishable")
        .await
        .expect("the broker confirmed the acknowledgement");

    wait_until_settled(&admin, sequence, Duration::from_secs(10))
        .await
        .expect("the command was acknowledged through the fragment's $JS.ACK permission");
    let stored = wait_for_acknowledgements_raw(&admin, 1).await;
    assert_eq!(
        stored, 1,
        "exactly the permitted acknowledgement was stored"
    );

    // Refusal 1: another evt.* subject. No PubAck ever arrives, and the server says why.
    let refused = context
        .publish("evt.vault.target.state_changed.v1", "{}".into())
        .await
        .expect("the publish itself is sent")
        .await;
    assert!(
        refused.is_err(),
        "a publish outside the allow list must not be acknowledged"
    );
    assert!(
        log_shows(&broker, "Publish Violation").await
            && log_shows(&broker, "evt.vault.target.state_changed.v1").await,
        "the server log must record the violation\n{}",
        broker.log_text()
    );
    assert_eq!(wait_for_acknowledgements_raw(&admin, 1).await, 1);

    // Refusal 2: CONSUMER.INFO on a durable that belongs to another identity.
    let foreign: Result<consumer::PullConsumer, _> = context
        .get_consumer_from_stream("ratatoskr_github_policy_acknowledged", EVENTS_STREAM)
        .await;
    assert!(
        foreign.is_err(),
        "a foreign durable must not be inspectable"
    );
    assert!(
        log_shows(
            &broker,
            "$JS.API.CONSUMER.INFO.ratatoskr_events.ratatoskr_github_policy_acknowledged"
        )
        .await,
        "the server log must record the foreign CONSUMER.INFO\n{}",
        broker.log_text()
    );
    let _ = std::fs::remove_dir_all(&directory);
}

/// R3-01: the VAULT stanza lets the identity subscribe to `_INBOX_vault.>` only, so the lane's
/// connection must ask for its replies on that prefix. With the options of the shipped lane the
/// identity verifies its durable, pulls the command, and publishes its acknowledgement with a
/// `PubAck`; each of those is a request whose reply is delivered on the inbox. Without the prefix
/// the first request times out because the reply subject is outside the subscription.
#[tokio::test]
async fn the_policy_lane_completes_jetstream_requests_under_its_inbox_prefix() {
    let Authorized {
        broker,
        directory,
        admin_seed,
        vault_seed,
        ..
    } = Authorized::shipped(Path::new(env!("CARGO_TARGET_TMPDIR")));
    let admin_client = connect(&broker.url(), &admin_seed, REQUEST_TIMEOUT).await;
    let admin = provision_topology(&admin_client).await.expect("topology");
    let command = command_bytes(Uuid::now_v7(), 1, &[REPO_A]).expect("a command");
    publish_command(&admin, command.clone(), "inbox-prefix-test")
        .await
        .expect("the command is stored");
    let answer = acknowledgement_envelope(
        &CommandEnvelope::from_json(&command).expect("the command parses"),
        Uuid::now_v7(),
        WireTimestamp::parse("2026-08-20T09:00:05Z").expect("a canonical timestamp"),
        &PolicyDecision::for_version(1, 0),
    )
    .expect("an acknowledgement")
    .to_canonical_json()
    .expect("its canonical form");

    let vault_client = connect_vault(&broker.url(), &vault_seed, REQUEST_TIMEOUT).await;
    let context = jetstream::context::ContextBuilder::new()
        .timeout(REQUEST_TIMEOUT)
        .build(vault_client);
    let durable: consumer::PullConsumer = context
        .get_consumer_from_stream(DURABLE, COMMANDS_STREAM)
        .await
        .expect("CONSUMER.INFO is answered on the inbox prefix");
    let mut messages = durable
        .fetch()
        .max_messages(1)
        .expires(Duration::from_secs(5))
        .messages()
        .await
        .expect("CONSUMER.MSG.NEXT is accepted");
    let message = futures_util::StreamExt::next(&mut messages)
        .await
        .expect("a command is delivered on the inbox prefix")
        .expect("the delivery is well formed");
    message
        .double_ack()
        .await
        .expect("the acknowledgement of the delivery is answered on the inbox prefix");
    let published = context
        .publish(ACKNOWLEDGEMENT_SUBJECT, answer.into())
        .await
        .expect("the acknowledgement subject is publishable")
        .await
        .expect("the PubAck is delivered on the inbox prefix");
    assert!(
        published.sequence > 0,
        "the broker stored the acknowledgement"
    );
    assert!(
        !broker.log_text().contains("Violation"),
        "nothing the lane does may touch a subject outside its permissions\n{}",
        broker.log_text()
    );
    let _ = std::fs::remove_dir_all(&directory);
}

/// The number of events the stream holds, through the helper that waits for at least `count`.
async fn wait_for_acknowledgements_raw(context: &jetstream::Context, count: u64) -> usize {
    wait_for_acknowledgements(context, count, Duration::from_secs(10))
        .await
        .expect("acknowledgements")
        .len()
}

/// The shipped lane, not a hand-written client, runs under the fragment's permissions: it
/// verifies its durable, pulls and acknowledges a command, decides it, and its relay publishes the
/// acknowledgement with headers and receives the broker's `PubAck`. Nothing in that path may be
/// refused, so the server log holds no violation.
#[tokio::test]
async fn the_shipped_lane_runs_under_the_vault_identity() {
    let Authorized {
        broker,
        directory,
        admin_seed,
        vault_seed,
        ..
    } = Authorized::shipped(Path::new(env!("CARGO_TARGET_TMPDIR")));
    let admin_client = connect(&broker.url(), &admin_seed, REQUEST_TIMEOUT).await;
    let admin = provision_topology(&admin_client).await.expect("topology");

    let seed_path = directory.join("vault.nkey");
    std::fs::write(&seed_path, &vault_seed).expect("the seed file");
    let fixture = TestDatabase::create().await.expect("a disposable database");
    let health = Arc::new(RuntimeState::new());
    let bus = BusConfig {
        url: broker.url(),
        nkey_seed_path: Some(seed_path),
    };
    let tasks = policy_bus::start(fixture.database.clone(), &bus, Arc::clone(&health))
        .await
        .expect("the lane starts under the Vault identity");

    let command_id = Uuid::now_v7();
    let command = command_bytes(command_id, 1, &[REPO_A]).expect("a command");
    let sequence = publish_command(&admin, command, "authorized-lane")
        .await
        .expect("the command is stored");
    wait_until_settled(&admin, sequence, Duration::from_secs(20))
        .await
        .expect("the lane pulled and acknowledged the command through the fragment's permissions");
    let acknowledgements = wait_for_acknowledgements(&admin, 1, Duration::from_secs(20))
        .await
        .expect("the relay published the acknowledgement through the fragment's permissions");
    assert_eq!(acknowledgements.len(), 1);
    assert_eq!(
        acknowledgements[0].subject, ACKNOWLEDGEMENT_SUBJECT,
        "the relay publishes on the one permitted subject"
    );

    // The broker stores the acknowledgement before its `PubAck` returns, and the relay marks the
    // row only after that `PubAck`, so the stream can hold the event a moment before the row is
    // marked. Wait for the mark instead of reading it once.
    let deadline = Instant::now() + Duration::from_secs(20);
    let published = loop {
        let published: i64 = sqlx::query_scalar(
            "select count(*) from git_vault.outbox
             where event_type = 'vault.backup_policy.acknowledged.v1'
               and published_at is not null",
        )
        .fetch_one(fixture.pool())
        .await
        .expect("the published count");
        if published > 0 || Instant::now() >= deadline {
            break published;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(published, 1, "the PubAck reached the relay");
    let checks = health.checks();
    let bus = checks
        .iter()
        .find(|check| check.name == CheckName::Bus)
        .expect("a configured bus is a named readiness check");
    assert_eq!(
        bus.state,
        CheckState::Pass,
        "the lane reports a connected bus"
    );
    let log = broker.log_text();
    assert!(
        !log.contains("Violation"),
        "the lane must not touch anything outside its permissions\n{log}"
    );

    for task in &tasks {
        task.abort();
    }
    fixture.cleanup().await.expect("cleanup");
    let _ = std::fs::remove_dir_all(&directory);
}
