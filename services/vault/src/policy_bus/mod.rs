//! The policy lane: GitHub's desired backup policy arrives as a command on the bus, Vault applies
//! it through the reconciliation cycle, and exactly one acknowledgement event answers it
//! (XR-021 CONTRACTS.md sections S01 to S04 and S09).
//!
//! The connection, the consumer, the relay and their supervision come from
//! `ratatoskr-service-runtime`. A part that stops working withdraws readiness and starts again;
//! the process keeps serving.

mod connection;
mod handler;

pub use connection::{BusConnectError, connect_options};

use std::time::Duration;

use ratatoskr_service_runtime::{
    Component, ConsumerSpec, NatsPublisher, Relay, RelaySettings, Supervisor, connect_when_up,
};
use ratatoskr_vault_core::config::BusConfig;
use ratatoskr_vault_http::RuntimeState;
use ratatoskr_vault_persistence::Database;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub use ratatoskr_vault_persistence::{ACKNOWLEDGEMENT_SUBJECT, POLICY_COMMAND_SUBJECT};

/// The stream Edge provisions for commands.
pub const COMMANDS_STREAM: &str = "ratatoskr_commands";

/// The stream Edge provisions for events.
pub const EVENTS_STREAM: &str = "ratatoskr_events";

/// The durable Edge provisions for this lane (S04).
pub const DURABLE: &str = "ratatoskr_vault_backup_policy";

/// The ack wait Edge provisions (S04). A longer decision reports its progress to the broker.
const ACK_WAIT: Duration = Duration::from_secs(30);

/// Starts the lane in the background and returns at once. The process serves meanwhile, and the
/// component `bus` is down until the first connection.
///
/// The returned task ends after [`RuntimeState::stop`] is cancelled, when each part has finished
/// its unit of work or `window` has passed.
pub fn start(
    database: Database,
    bus: BusConfig,
    state: &RuntimeState,
    window: Duration,
) -> JoinHandle<()> {
    let mut tasks = Supervisor::new(state.components().clone(), state.stop().clone());
    // Registered here, so the process cannot report ready before the lane has reported at all.
    let connection = state.components().component("bus");
    let stop = state.stop().clone();
    tokio::spawn(async move {
        join_bus(&mut tasks, &connection, &stop, &database, &bus).await;
        stop.cancelled().await;
        if let Err(error) = tasks.drain(window).await {
            tracing::warn!(%error, "background work was aborted at the end of its window");
        }
    })
}

/// Connects as soon as the bus answers, and then starts the relay and the consumer. Returns early
/// when `stop` is cancelled first.
async fn join_bus(
    tasks: &mut Supervisor,
    connection: &Component,
    stop: &CancellationToken,
    database: &Database,
    bus: &BusConfig,
) {
    let connected = connect_when_up(connection, stop, || Box::pin(connection::connect(bus))).await;
    let Some(client) = connected else {
        return;
    };
    tasks.spawn_relay(Relay::new(
        database.pool().clone(),
        database.outbox().clone(),
        NatsPublisher::new(client.clone()),
        RelaySettings {
            // `backup_policy_commands` refers to the row of each answer, so none may be deleted.
            keep_published: None,
            ..RelaySettings::default()
        },
    ));
    tasks.spawn_consumer(
        client,
        ConsumerSpec::new(COMMANDS_STREAM, DURABLE, [POLICY_COMMAND_SUBJECT], ACK_WAIT),
        handler::PolicyProcessor::new(database.clone()),
    );
}
