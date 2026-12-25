# Service runtime

How the `ratatoskr-vault` process starts, what stops the start, and how it shuts down. The operator and the
supervisor of the process see it. [Operator health](operator-health.md) describes the endpoints.

## Start

The order is fixed:

1. Load and validate the configuration.
2. Install telemetry.
3. Build the routes. With a database, connect to it and apply the schema. With a bus, start the
   [backup policy lane](backup-policy-lane.md) in the background, and with the storage settings the [worker](worker.md).
4. Probe the database once and bind the admin listener, and with a database the listener of the
   [read routes](read-routes.md).
5. Mark the startup as complete.

- The process binds no public listener. The read routes listen on loopback only, and never with the admin endpoints.
- It warns at startup when `RATATOSKR__ADMIN__BIND` is not loopback, and when no OTLP endpoint is set.
- An unreachable database stops the start, and the process never reports readiness.
- A bus that is down does not stop the start. The process serves its endpoints, is not ready, and tries the
  connection again after 1, 2, 4 seconds and so on, up to 30 seconds.
- The binary runs the admin endpoints, the policy lane and the [worker](worker.md). The worker also runs
  the retention of snapshots.

## Exit codes

| Code | Reason |
| --- | --- |
| 0 | A clean stop after SIGTERM or SIGINT, a valid `check-config`, or a command that was carried out |
| 1 | Telemetry does not start, the database cannot be reached or prepared, a listener does not bind, or a command names something that does not exist |
| 64 | The arguments are not understood. Nothing starts |
| 78 | The configuration is invalid. A report without values goes to stderr and no listener is bound |

`ratatoskr-vault check-config` loads and validates the environment and prints the effective configuration to
stderr with every secret redacted, or the failure report. It binds nothing.

## Commands for the operator

They need the environment of the service, run beside it and write to stderr.

| Command | Does |
| --- | --- |
| `ratatoskr-vault pins <owner/name or target id>` | Lists the snapshots of a repository and its wiki that still have their bytes, with the active pins |
| `ratatoskr-vault pin <snapshot id> <reason>` | Pins a snapshot as `operator` and prints the id of the pin. The reason has at most 255 bytes and no control character |
| `ratatoskr-vault unpin <pin id>` | Releases a pin of any source. The next retention pass can plan the snapshot, with a new grace |

A snapshot whose deletion has started cannot be pinned any more.

Git starts `ratatoskr-vault git-credential` by itself ([Git execution](git-execution.md)). It is no command for
the operator, and the usage text does not name it.

## Background work

The connection to the bus, the outbox relay and the consumer come from the crate `ratatoskr-service-runtime`
of `ratatoskr-contracts`. Its spec describes their rules.

The worker is a task of the same kind and runs beside the lane.

- Each part is a component of the [readiness](operator-health.md) answer.
- A part that fails, returns or panics is logged and starts again after 1 to 30 seconds. Until then its
  component is down. The process does not exit, and the other parts go on.
- After a lost connection the client connects again by itself, and the parts start again on it.

## Stop

On SIGTERM or SIGINT:

1. Readiness fails at once. Liveness still answers 200. The background work takes nothing new and finishes
   its current message. A running job of the worker is cancelled and returned.
2. The listeners stay open and still accept requests for `RATATOSKR__SHUTDOWN__DRAIN_SECONDS`.
3. The listeners close, and requests in flight get up to `RATATOSKR__SHUTDOWN__GRACE_SECONDS`. After that the
   process logs a warning and goes on.
4. The process waits for the background work. What still runs when the sum of the two times has passed since
   the signal is aborted, and its message is delivered again later.
5. The database pool closes, telemetry is flushed, and the process exits 0.

A second signal skips the waits.

## Unit

`deploy/systemd/ratatoskr-vault.service` runs `/usr/local/bin/ratatoskr-vault` as the user `ratatoskr-vault`,
which `deploy/sysusers.d/ratatoskr-vault.conf` declares.

- It reads `/etc/ratatoskr/vault.conf` and runs `check-config` before each start.
- It may write only the four data roots that `.env.example` names, and its log.
- It gives the process 130 seconds to stop, more than any valid configuration needs.
- The memory, CPU and task limits include the Git processes. They are starting values, not measurements.

## Release artifact

Each commit on `main` that passes the gate and the arm64 smoke test publishes
`ghcr.io/po4yka/ratatoskr-vault:sha-<full commit SHA>`: the one binary `ratatoskr-vault` for `linux/arm64` and
glibc 2.36, with `SHA256SUMS`, an SBOM and a build-provenance attestation. The rules are in
[release-artifacts](https://github.com/po4yka/ratatoskr-workspace/blob/main/docs/specs/release-artifacts.md) of the
workspace. The `runtime` stage of the `Dockerfile` serves the smoke test only and is not published.

- The smoke test runs on `aarch64`: `check-config`, readiness with a PostgreSQL database and the worker, SIGTERM
  and exit 0. The Git of Debian 12 gets a login from the binary. It calls neither GitHub nor a replica.
- The host needs Git, a CA bundle for https, and `/bin/sh`. It needs `git-lfs` only when a policy asks for LFS.
- The four data roots exist before the first start of the unit, and belong to `ratatoskr-vault` with mode 0700. The
  unit keeps their parent read-only, so the service cannot create them.

Tests: `services/vault/tests/boot.rs`, `services/vault/tests/policy_bus_process.rs`,
`services/vault/tests/unit_file.rs`.
