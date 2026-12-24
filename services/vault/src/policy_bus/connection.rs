//! The broker connection: an nkey identity read from a file at runtime.

use async_nats::ConnectOptions;
use ratatoskr_vault_core::config::BusConfig;

/// The inbox prefix of the Vault identity (XR-021 CONTRACTS.md section R3-01). The VAULT stanza of
/// the reviewed ACL lets the identity subscribe to `_INBOX_vault.>` only, so every `JetStream` reply
/// must arrive on this prefix; the shared `_INBOX.>` namespace is not permitted to it.
const INBOX_PREFIX: &str = "_INBOX_vault";

/// Why the broker connection could not be opened. The text names no endpoint, path or credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum BusConnectError {
    /// The nkey seed file could not be read.
    #[error("the nkey seed file could not be read; check RATATOSKR__BUS__NKEY_SEED_PATH")]
    Seed,
    /// The broker could not be reached or refused the identity.
    #[error("the broker could not be reached; check RATATOSKR__BUS__URL and the nkey identity")]
    Connect,
}

/// The connection options of the lane: the nkey identity when a seed is given, and the inbox
/// prefix in every case.
///
/// One function for the shipped lane and for the tests that run the Vault identity against a
/// broker enforcing its ACL, so a test that passes proves the options the process uses.
#[must_use]
pub fn connect_options(seed: Option<&str>) -> ConnectOptions {
    let options = match seed {
        Some(seed) => ConnectOptions::with_nkey(seed.trim().to_owned()),
        None => ConnectOptions::new(),
    };
    options.custom_inbox_prefix(INBOX_PREFIX)
}

/// Connects with the configured identity. The client connects again by itself after a loss.
pub(super) async fn connect(bus: &BusConfig) -> Result<async_nats::Client, BusConnectError> {
    let seed = match bus.nkey_seed_path.as_ref() {
        Some(path) => Some(
            tokio::fs::read_to_string(path)
                .await
                .map_err(|_| BusConnectError::Seed)?,
        ),
        None => None,
    };
    connect_options(seed.as_deref())
        .connect(bus.url.as_str())
        .await
        .map_err(|_| BusConnectError::Connect)
}
