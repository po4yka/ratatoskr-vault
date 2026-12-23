# Service runtime

How the `ratatoskr-vault` process starts, what stops the start, and how it shuts down. The operator and the
supervisor of the process see it. [Operator health](operator-health.md) describes the endpoints.

## Start

The order is fixed:

1. Load and validate the configuration.
2. Install telemetry.
3. Build the routes. With a database, connect to it and apply the schema. With a bus, start the
   [backup policy lane](backup-policy-lane.md).
4. Probe the database once and bind the admin listener.
5. Mark the startup as complete.

- The process binds no public listener. The admin listener is the only one.
- It warns at startup when `RATATOSKR__ADMIN__BIND` is not loopback, and when no OTLP endpoint is set.
- An unreachable database stops the start, and the process never reports readiness.
- The binary runs the admin endpoints and the policy lane. The mirror, collector, snapshot, replication,
  verification and retention workflows are library code, and nothing schedules them yet.

## Exit codes

| Code | Reason |
| --- | --- |
| 0 | A clean stop after SIGTERM or SIGINT, or a valid `check-config` |
| 1 | Telemetry does not start, the database or the policy lane cannot start, a listener does not bind, or a background task ends before a signal |
| 78 | The configuration is invalid. A report without values goes to stderr and no listener is bound |

`ratatoskr-vault check-config` loads and validates the environment and prints the effective configuration to
stderr with every secret redacted, or the failure report. It binds nothing.

## Stop

On SIGTERM or SIGINT:

1. Readiness fails at once. Liveness still answers 200.
2. The listeners stay open and still accept requests for `RATATOSKR__SHUTDOWN__DRAIN_SECONDS`.
3. The listeners close, and requests in flight get up to `RATATOSKR__SHUTDOWN__GRACE_SECONDS`. After that the
   process logs a warning and goes on.
4. The background tasks stop, then the database pool closes, telemetry is flushed, and the process exits 0.

A second signal skips the two waits.

Tests: `services/vault/tests/boot.rs`, `crates/http/tests/supervision.rs`.
