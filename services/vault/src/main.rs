//! The `ratatoskr-vault` deployable.
//!
//! Typed configuration, telemetry, the admin plane, the `git_vault` schema, the policy lane when a
//! bus is configured (XR-021): the consumer of GitHub's desired backup policy and the relay of
//! Vault's events. And the worker when the storage roots are configured: it clones, fetches,
//! snapshots, checks, copies and drills what the policy asked for.
//!
//! This binary owns the schema: it applies `schema.sql` to a fresh database at startup. There is
//! one process per deployment and one schema owner, which is what makes the advisory-locked apply
//! in `ratatoskr_vault_persistence` safe.

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use ratatoskr_vault::operator;
use ratatoskr_vault::policy_bus;
use ratatoskr_vault::read_api::{self, Budgets};
use ratatoskr_vault::worker::{self, WorkerSettings};
use ratatoskr_vault_core::config::VaultConfig;
use ratatoskr_vault_gitrunner::helper;
use ratatoskr_vault_http::{RuntimeState, Serving};

/// What this deployable contributes to the process lifecycle: connect the database it is
/// configured with, apply the schema it owns, and refuse to start when either fails.
struct VaultRoutes;

impl ratatoskr_vault_http::ServiceRoutes for VaultRoutes {
    async fn build(
        self,
        config: &VaultConfig,
        health: &Arc<RuntimeState>,
    ) -> Result<Serving, String> {
        // A database is optional at this milestone: a process without one serves its probes and
        // reports no database check. A process WITH one that cannot be reached must not start —
        // reporting ready and then failing every future request is the failure mode this refusal
        // exists to prevent.
        let database = match config.database.as_ref() {
            Some(database) => Some(
                ratatoskr_vault_persistence::Database::connect(database)
                    .await
                    .map_err(|error| {
                        format!("the database could not be reached: {error}; check RATATOSKR__DATABASE__URL")
                    })?,
            ),
            None => None,
        };

        if let Some(database) = database.as_ref() {
            database
                .apply_schema()
                .await
                .map_err(|error| format!("the git_vault schema could not be applied: {error}"))?;
        }

        // The lane needs the database it writes to; configuration refuses a bus without one
        // (exit 78), so both are present here or the lane is not configured at all. A broker that
        // is down does not stop the start: the process serves and reports the bus as not ready.
        let window =
            Duration::from_secs(config.shutdown.drain_seconds + config.shutdown.grace_seconds);
        let lane = match (config.bus.clone(), database.clone()) {
            (Some(bus), Some(database)) => Some(policy_bus::start(database, bus, health, window)),
            _ => None,
        };
        if let Some((needed_bytes, budget_bytes)) = config.snapshot_budget_shortfall() {
            tracing::warn!(
                needed_bytes,
                budget_bytes,
                "the snapshot budget is too small for all mirrors when every repository changes"
            );
        }
        // The worker reads its work from the database, so it also runs while the bus is down.
        let service_binary = std::env::current_exe()
            .map_err(|error| format!("the path of this program cannot be read: {error}"))?;
        let worker = WorkerSettings::from_config(config, service_binary)
            .zip(database.clone())
            .map(|(settings, database)| worker::start(database, settings, health, window));
        if worker.is_none() {
            tracing::warn!(
                "no repository is mirrored: the worker needs the settings DATABASE, MIRROR, \
                 SNAPSHOTS and VERIFICATION"
            );
        }
        let background = tokio::spawn(async move {
            // Dropping this task at the end of the grace window must stop both parts.
            let mut parts = tokio::task::JoinSet::new();
            for part in [lane, worker].into_iter().flatten() {
                parts.spawn(async move {
                    let _stop = AbortOnDrop(part.abort_handle());
                    let _ended = part.await;
                });
            }
            while parts.join_next().await.is_some() {}
        });

        let budgets = Budgets::from_config(config);
        Ok(Serving {
            routes: database
                .clone()
                .map(|database| read_api::router(database, budgets)),
            database,
            background: Some(background),
        })
    }
}

/// Aborts a task when its owner goes away.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn main() -> ExitCode {
    let words: Vec<String> = std::env::args().skip(1).collect();
    // Git starts this binary to ask for the token. It needs no configuration and no runtime.
    if let Some((command, rest)) = words.split_first()
        && command == helper::HELPER_COMMAND
    {
        return match helper::answer(rest, &mut std::io::stdin(), &mut std::io::stdout()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(reason) => {
                eprintln!("ratatoskr-vault: {command}: {reason}");
                ExitCode::FAILURE
            }
        };
    }
    serve_or_command(&words)
}

#[tokio::main]
async fn serve_or_command(words: &[String]) -> ExitCode {
    match words.first().map(String::as_str) {
        None => ratatoskr_vault_http::run(VaultRoutes).await,
        Some("check-config") => ratatoskr_vault_http::check_config(),
        Some(_) => operator::run(words).await,
    }
}
