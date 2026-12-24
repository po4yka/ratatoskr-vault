# Backup policy lane

How Vault receives the backup policy of Ratatoskr GitHub over NATS JetStream, applies it, and answers. The
producer of the policy sees the answer, and the operator of the host sees the readiness checks. The lane
runs only when a bus is configured, and a bus without a database is a configuration error.

## Commands

- Vault consumes `vault.backup_policy.apply_requested.v1` through the durable consumer
  `ratatoskr_vault_backup_policy` on the stream `ratatoskr_commands`, subject
  `cmd.vault.backup_policy.apply_requested.v1`.
- Edge provisions the durable, and Vault never creates it. At the start Vault checks the filter subject,
  explicit acknowledgement, the 30-second acknowledgement wait and the unlimited delivery count. A
  difference or an unreachable broker stops the start.
- Vault reads up to 8 commands at a time and decides them one after another.
- These commands are terminated, so they are not redelivered, and they write nothing: bytes that do not
  decode, another command type, a producer other than `ratatoskr-github`, a command with a tenant, and a
  value that Vault cannot use. The log names only a class.
- A transient storage failure is a negative acknowledgement with a delay of 2 seconds.

## From a policy to desired state

One `DesiredBackupPolicy` describes the whole catalogue. Vault turns it into
[deliveries](desired-state-ingestion.md) of the source `github-policy`:

- One `git_mirror` delivery for each repository in the document.
- One `none` delivery for each repository that this source governed before and that the document omits.

Every delivery has the provider `github`, the `repository:<uuid>` wire string as the external repository id,
the policy version as the revision, the correlation `backup_policy:<version>`, and the message id
`UUIDv5(command_id, repository_ref)`.

A version that is not above the last applied version is refused as `PolicyVersionNotMonotonic`. It gives no
deliveries and changes no target.

## The answer

- Each decided command gets exactly one `vault.backup_policy.acknowledged.v1`:

  | Outcome | When |
  | --- | --- |
  | `accepted` | The version moved the last applied version |
  | `rejected`, reason `policy_version_not_monotonic` | The version is not above the last applied version |

- The event names the acknowledged version, the outcome, the reasons, and `last_applied_policy_version`, the
  value before the decision. Its producer is `ratatoskr-vault`, the aggregate and the correlation are
  `backup_policy:<version>`, and the causation is `command:<id>`.
- The decision in `git_vault.backup_policy_commands` and the answer in the outbox are durable before Vault
  acknowledges the command to the broker.
- A redelivery of a decided command adds no inbox, revision, command or outbox row and no second answer. After
  a crash between the apply and the decision, the redelivery decides again with the same message ids.

## The relay

- The relay publishes only outbox rows of the type `vault.backup_policy.acknowledged.v1`, to
  `evt.vault.backup_policy.acknowledged.v1`. Every other event type stays unpublished and unchanged.
- `Nats-Msg-Id` is the event id. `published_at` is set only after JetStream confirms the publish.
- A failed publish leaves the row unpublished, counts the attempt, stores the class
  `publish_unacknowledged`, and delays the next attempt by 1, 2, 4 seconds and so on, up to 300 seconds.
- A pass handles up to 16 rows. It starts on a new answer or after 1 second.
- `vault_outbox_publications_total{outcome}` counts each attempted row as `published` or `failed`.

## Readiness

- `bus` fails when the connection to the broker is lost. The lane then ends, and the process exits non-zero.
- `bus_publish` fails when the last pass failed for at least one row, and the oldest unpublished answer has at
  least 3 failed attempts or is older than 300 seconds. It passes again when no unpublished answer has a
  recorded failure. A failed check stops neither the relay nor the process.

## Identity and deployment files

- `deploy/nats/identity.conf` is the VAULT part of the reviewed broker ACL. It allows a publish only to the
  subject of the answer, to `evt.platform.notification.raised.v1`, and to the `INFO`, `MSG.NEXT` and `ACK`
  subjects of `ratatoskr_vault_backup_policy`, and a subscription only to `_INBOX_vault.>`. Vault publishes
  no notification: nothing uses that right yet. The lane connects with the inbox prefix `_INBOX_vault`. Any
  other `evt.*` subject and any other durable are refused.
- `deploy/systemd/vault.conf.example` sets the admin listener `127.0.0.1:9570`, the bus URL
  `nats://127.0.0.1:4222`, `RATATOSKR__BUS__NKEY_SEED_PATH` as `/etc/ratatoskr/vault.nkey`, and the database
  URL `postgres://ratatoskr_vault:CHANGE-ME@127.0.0.1:5432/ratatoskr`. A test loads the file through the
  configuration loader.
- `deploy/postgres/role.sql` creates the role `ratatoskr_vault` with `connect` and `create` on the database
  `ratatoskr`. The role has no password, no superuser right and no access to `public`. The schema applies as
  that role on a database without `git_vault`.

Tests: `services/vault/tests/policy_bus.rs`, `services/vault/tests/policy_bus_process.rs`,
`services/vault/tests/authorized_bus.rs`, `services/vault/tests/boot.rs`, `crates/core/tests/policy_feed.rs`,
`crates/persistence/tests/policy_state.rs`, `crates/persistence/tests/outbox_relay.rs`.
