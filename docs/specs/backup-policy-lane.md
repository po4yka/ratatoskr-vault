# Backup policy lane

How Vault receives the backup policy of Ratatoskr GitHub over NATS JetStream, applies it, and answers. The
producer of the policy sees the answer, and the operator of the host sees the readiness checks. The lane
runs only when a bus is configured, and a bus without a database is a configuration error.

## Commands

- Vault consumes `vault.backup_policy.apply_requested.v1` through the durable consumer
  `ratatoskr_vault_backup_policy` on the stream `ratatoskr_commands`, subject
  `cmd.vault.backup_policy.apply_requested.v1`.
- Edge provisions the durable, and Vault never creates it. Before it reads, Vault checks the filter subject,
  explicit acknowledgement, the 30-second acknowledgement wait and the unlimited delivery count. A missing
  or different durable fails readiness, and Vault looks again after 1 to 30 seconds.
- Vault takes one command at a time. A command that needs longer than the acknowledgement wait reports its
  progress, so the broker does not deliver it a second time meanwhile.
- These commands are terminated, so they are not redelivered, and they write nothing: bytes that do not
  decode, another command type, a producer other than `ratatoskr-github`, a command with a tenant, and a
  value that Vault cannot use. The log names only a class.
- The broker limits the size of one message. The configuration of the fleet sets `max_payload: 8MB`, which is 8,388,608
  bytes. A policy with 3,000 entries of one user and short names measured 216 bytes for each entry, which gives about
  38,800 repositories. Each more character of a name costs 1 byte and each more user 39 bytes, so an entry with 40 more
  characters and a second user gives about 28,400.
- A transient storage failure is a negative acknowledgement with a delay of 2 seconds.

## From a policy to desired state

One `DesiredBackupPolicy` describes the whole catalogue. Vault turns it into
[deliveries](desired-state-ingestion.md) of the source `github-policy`:

- One `git_mirror` delivery for each repository in the document.
- One `none` delivery for each repository that this source governed before and that the document omits.

A delivery carries the owner and the name of the repository, its users, its cadence and its size, as far as the entry
has them. Priority and exclusions are not used.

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

- Vault keeps the inbox row of a delivery for 8 days, one day longer than the streams keep a message. The
  decision ledger stays, so a later redelivery is still harmless.

## The relay

- The relay of `ratatoskr-service-runtime` publishes every row of the outbox. The table accepts only
  `evt.vault.backup_policy.acknowledged.v1`. Facts without a subject on the bus are in
  [`git_vault.events`](git-vault-schema.md#messages-and-events) and are not published.
- `Nats-Msg-Id` is the event id. `published_at` is set only after JetStream confirms the publish.
- A failed publish leaves the row unpublished, counts the attempt, stores the class `publish_failed`, and
  delays the next attempt by 2, 4, 8 seconds and so on, up to 300 seconds. Other rows do not wait for it.
- A broker that denies the subject looks the same as one that does not answer. The log of the broker shows a
  `Publish Violation`.
- A message that is larger than the broker accepts is undeliverable. It is never tried again, and
  `vault_outbox_undeliverable` counts it. No other failure ends the attempts.
- Nothing deletes a published row. `git_vault.backup_policy_commands` is evidence and refers to the row of
  each answer, so the relay keeps them (`keep_published: None`). The table grows by one small row for each
  decided command.

## Readiness

[Operator health](operator-health.md) lists the checks of the lane. `outbox` fails when the oldest unpublished
answer has at least 3 failed attempts, or failed once and is older than 300 seconds. A failed check stops
neither the relay nor the process.

## Identity and deployment files

- `deploy/nats/identity.conf` is the VAULT part of the reviewed broker ACL. It allows a publish only to the
  subject of the answer, to `evt.platform.notification.raised.v1`, and to the `INFO`, `MSG.NEXT` and `ACK`
  subjects of `ratatoskr_vault_backup_policy`, and a subscription only to `_INBOX_vault.>`.
  [Notifications](notifications.md) uses the second subject. The lane connects with the inbox prefix `_INBOX_vault`. Any
  other `evt.*` subject and any other durable are refused.
- `deploy/systemd/vault.conf.example` sets the admin listener `127.0.0.1:9570`, the bus URL
  `nats://127.0.0.1:4222`, `RATATOSKR__BUS__NKEY_SEED_PATH` as `/etc/ratatoskr/vault.nkey`, and the database
  URL `postgres://ratatoskr_vault:CHANGE-ME@127.0.0.1:5432/ratatoskr`. It also sets the three storage sections, so
  the [worker](worker.md) runs. Its signing seed is a placeholder that the service refuses. A test loads the file
  through the configuration loader.
- `deploy/postgres/role.sql` creates the role `ratatoskr_vault` with `connect` and `create` on the database
  `ratatoskr`. The role has no password, no superuser right and no access to `public`. The schema applies as
  that role on a database without `git_vault`.

Tests: `services/vault/tests/policy_bus.rs`, `services/vault/tests/policy_bus_process.rs`,
`services/vault/tests/authorized_bus.rs`, `services/vault/tests/boot.rs`, `crates/core/tests/policy_feed.rs`,
`crates/persistence/tests/policy_state.rs`, `crates/persistence/tests/messaging_tables.rs`.
