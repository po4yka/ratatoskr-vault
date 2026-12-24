//! The outbox and the inbox of `ratatoskr-service-runtime` in the `git_vault` schema.

use ratatoskr_service_runtime::{Inbox, Outbox, SchemaName};
use sqlx::postgres::PgPool;

use crate::{Database, PersistenceError};

/// The subject of Vault's answer to a policy command.
pub const ACKNOWLEDGEMENT_SUBJECT: &str = "evt.vault.backup_policy.acknowledged.v1";

/// The subject of the command that carries desired state. The inbox keeps it with each delivery.
pub const POLICY_COMMAND_SUBJECT: &str = "cmd.vault.backup_policy.apply_requested.v1";

/// The schema that holds both tables.
const SCHEMA_NAME: &str = "git_vault";

impl Database {
    /// The handle over an open pool.
    pub(crate) fn over(pool: PgPool) -> Result<Self, PersistenceError> {
        let schema = SchemaName::parse(SCHEMA_NAME).map_err(PersistenceError::SchemaName)?;
        Ok(Self {
            pool,
            outbox: Outbox::new(schema.clone()),
            inbox: Inbox::new(schema),
        })
    }

    /// The outbox, for the relay and for a transaction that queues a message.
    #[must_use]
    pub const fn outbox(&self) -> &Outbox {
        &self.outbox
    }

    /// Deletes inbox rows that are older than any redelivery, when that is due. A failure is only
    /// logged.
    pub async fn clean_up_inbox(&self) {
        self.inbox.clean_up(&self.pool).await;
    }

    /// How many outbox messages will never be published. Each one needs a person.
    ///
    /// # Errors
    ///
    /// [`PersistenceError::Query`] when the count cannot be read.
    pub async fn undeliverable_messages(&self) -> Result<i64, PersistenceError> {
        let mut connection = self.pool.acquire().await.map_err(PersistenceError::Query)?;
        self.outbox
            .stats(&mut connection)
            .await
            .map(|stats| stats.undeliverable)
            .map_err(PersistenceError::Query)
    }
}
