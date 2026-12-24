//! The facts readiness is computed from, and the checks it reports.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use ratatoskr_service_runtime::{ComponentState, Readiness};
use ratatoskr_vault_telemetry::metrics::VAULT_READINESS;
use tokio_util::sync::CancellationToken;

/// No database is configured for this deployment.
const DATABASE_ABSENT: u8 = 0;
/// The last probe answered.
const DATABASE_UP: u8 = 1;
/// The last probe did not answer.
const DATABASE_DOWN: u8 = 2;

/// The facts readiness is computed from.
///
/// Shared by the admin router, which reads it, and the shutdown sequence, which writes it.
#[derive(Debug)]
pub struct RuntimeState {
    /// Configuration validated, telemetry installed, every configured listener bound.
    startup_complete: AtomicBool,
    /// A shutdown signal arrived.
    draining: AtomicBool,
    /// The database: 0 not configured, 1 answering, 2 not answering. Three states rather than a
    /// `bool`, because "no database" and "a database that is down" must not report the same thing.
    database: AtomicU8,
    /// The supervised tasks and the bus connection. Each one reports its own state.
    components: Readiness,
    /// Cancelled at the first shutdown signal: supervised work finishes its unit and stops.
    stop: CancellationToken,
}

impl RuntimeState {
    /// A process that has bound nothing yet: readiness fails, liveness does not.
    #[must_use]
    pub fn new() -> Self {
        let state = Self {
            startup_complete: AtomicBool::new(false),
            draining: AtomicBool::new(false),
            database: AtomicU8::new(DATABASE_ABSENT),
            components: Readiness::new(),
            stop: CancellationToken::new(),
        };
        state.publish_readiness();
        state
    }

    /// Every listener is bound and telemetry is up. Set exactly once.
    pub fn mark_startup_complete(&self) {
        self.startup_complete.store(true, Ordering::Release);
        self.publish_readiness();
    }

    /// Record what the latest database probe found.
    ///
    /// Called by the prober, not by a request: a readiness probe must not open a connection, or a
    /// saturated pool would make the health check the thing that finishes it off.
    pub fn set_database_reachable(&self, reachable: bool) {
        self.database.store(
            if reachable {
                DATABASE_UP
            } else {
                DATABASE_DOWN
            },
            Ordering::Release,
        );
        self.publish_readiness();
    }

    /// What the last database probe found, or `None` when no database is configured.
    #[must_use]
    pub fn database_reachable(&self) -> Option<bool> {
        match self.database.load(Ordering::Acquire) {
            DATABASE_ABSENT => None,
            state => Some(state == DATABASE_UP),
        }
    }

    /// Where the supervised tasks and the bus connection report. A component is a check from the
    /// moment it is registered.
    #[must_use]
    pub const fn components(&self) -> &Readiness {
        &self.components
    }

    /// The token that stops the supervised tasks.
    #[must_use]
    pub const fn stop(&self) -> &CancellationToken {
        &self.stop
    }

    /// A shutdown signal arrived. Readiness fails immediately; the listeners stay open.
    pub fn begin_draining(&self) {
        self.draining.store(true, Ordering::Release);
        self.publish_readiness();
    }

    /// The readiness checks, sorted by name.
    ///
    /// A `Vec`, never a map, so two consecutive probe bodies are byte-identical and `diff` is a
    /// usable tool at 03:00. There is deliberately no registry and no trait: a trait with one
    /// implementation is the abstraction this project rejects.
    #[must_use]
    pub fn checks(&self) -> Vec<Check> {
        let draining = self.draining.load(Ordering::Acquire);
        let started = self.startup_complete.load(Ordering::Acquire);
        let mut checks = vec![
            Check::own("drain", !draining, "shutdown_requested"),
            Check::own("startup", started, "startup_incomplete"),
        ];
        // A database that is not configured reports NO check at all, not a passing one: a passing
        // check for something that does not exist is the readiness equivalent of an always-zero
        // metric.
        if let Some(up) = self.database_reachable() {
            checks.push(Check::own("database", up, "dependency_unavailable"));
        }
        for (name, state) in self.components.components() {
            let reason = match state {
                ComponentState::Ready => None,
                ComponentState::Down(reason) => Some(reason),
                _ => Some("unknown"),
            };
            checks.push(Check {
                name,
                state: CheckState::from_pass(reason.is_none()),
                reason,
            });
        }
        checks.sort_by(|left, right| left.name.cmp(&right.name));
        checks
    }

    /// Whether new work may be routed to this process: every reported check passes. A dependency
    /// that is configured and down is a failed check, never a ready process beside it.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.checks()
            .iter()
            .all(|check| check.state == CheckState::Pass)
    }

    /// Sets `vault_readiness`, the aggregate of [`Self::checks`].
    ///
    /// A component changes its state without telling this type, so the metrics route calls this
    /// before it renders.
    pub(crate) fn publish_readiness(&self) {
        let value = if self.is_ready() { 1.0 } else { 0.0 };
        metrics::gauge!(VAULT_READINESS).set(value);
    }
}

impl Default for RuntimeState {
    fn default() -> Self {
        Self::new()
    }
}

/// One readiness check.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Check {
    /// The logical name of the subject. Never a hostname, port, DSN or driver message.
    pub name: String,
    /// Whether the subject passes.
    pub state: CheckState,
    /// Why it does not, when it does not. A fixed class, NEVER a formatted dependency error: a
    /// driver message can carry a host, a port, a user name and sometimes a password.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

impl Check {
    /// A check of a fact that this type holds itself.
    fn own(name: &str, pass: bool, reason: &'static str) -> Self {
        Self {
            name: name.to_owned(),
            state: CheckState::from_pass(pass),
            reason: (!pass).then_some(reason),
        }
    }
}

/// Whether one check passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    /// The subject is healthy.
    Pass,
    /// The subject is not healthy.
    Fail,
}

impl CheckState {
    /// The state a boolean subject is in.
    fn from_pass(pass: bool) -> Self {
        if pass { Self::Pass } else { Self::Fail }
    }
}
