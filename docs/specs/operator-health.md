# Operator health

The admin endpoints that an operator, a supervisor or a metrics scraper reads. They share the admin listener
of the [service runtime](service-runtime.md).

| Path | Answer |
| --- | --- |
| `GET /health/live` | 200 with `state: live`, from the bind until the exit |
| `GET /health/ready` | 200 with `state: ready`, or 503 with `state: not_ready` |
| `GET /metrics` | Prometheus text, `text/plain; version=0.0.4` |
| `GET /version` | `service`, `version`, `git_sha` and `rust_version` |

- Every response has `Cache-Control: no-store`, also the bare 404 of an unknown path.
- The bodies are plain JSON or text. They carry no client error envelope.
- `git_sha` is `unknown` when the build did not supply it.
- `/metrics` renders the registry of the process, and there is no second metrics server. It contains a
  build-info series, `vault_build_info`. The gauge `vault_readiness` is 1 when readiness answers 200, and 0
  otherwise. The gauge `vault_outbox_undeliverable` is the number of messages that the relay gave up, read
  every 5 seconds. Each one needs a person.

## Liveness

Liveness consults neither the database nor any other dependency. It answers 200 during the drain too.

## Readiness

Readiness is 200 only when every reported check passes. The body lists the checks by name in alphabetical
order, each with `pass` or `fail`. A failed check has one reason, a fixed class without a host or an error
text.

| Check | Fails when | Reason |
| --- | --- | --- |
| `bus` | The first connection to the broker is not made yet | `starting`, `disconnected` |
| `database` | The last background probe failed | `dependency_unavailable` |
| `drain` | A shutdown signal arrived | `shutdown_requested` |
| `outbox` | The relay does not run, or its oldest message is stuck | `starting`, `restarting`, `publish_failed` |
| `worker` | The [worker](worker.md) cannot read its work | `starting`, `restarting`, `database_unavailable` |
| `ratatoskr_vault_backup_policy` | The consumer of the policy commands does not run, or one command takes more than 10 minutes | `starting`, `restarting`, `message_overdue` |
| `startup` | A configured listener is not bound yet | `startup_incomplete` |

- `outbox` and `ratatoskr_vault_backup_policy` appear after the first connection to the broker. A connection
  that is lost later fails them, not `bus`.
- A component that has stopped at a shutdown has the reason `stopped`.
- A dependency that is not configured has no check.
- The database is probed in the background every 5 seconds. A readiness request never opens a connection.
- Two requests without a state change between them return the same bytes.

Tests: `crates/http/tests/admin.rs`, `services/vault/tests/policy_bus_process.rs`,
`services/vault/tests/boot.rs`.
