# `git_vault` schema

The PostgreSQL schema that Vault owns. No other service reads or writes it. The topic specs explain what the
rows mean. This page lists the rules that the database itself enforces.

## Definition and application

- The schema is one file, `schema.sql`, embedded in the binary. A change edits the file in place. There is no
  migration and no version history.
- Vault applies the file in one transaction, under a PostgreSQL advisory lock, and only when the schema
  `git_vault` is absent. A second apply succeeds and changes nothing, and two processes that start together
  do not fail.
- Vault does not detect that a database holds an older definition of the schema.

## Conventions

- A primary key is a UUID that the application creates. The database has no default for it.
- A closed vocabulary is checked text, not a PostgreSQL enum. A value outside it is refused.
- A time is `timestamptz`. A SHA-256 value is 32 bytes in a column with the suffix `_hash`.
- No foreign key crosses the schema boundary, and no column holds a credential.

## Tables

| Subject | Tables |
| --- | --- |
| Targets | `targets`, `target_users`, `raised_alarms`, `desired_state_revisions`, `target_work` |
| Mirrors | `mirrors`, `sync_runs`, `mirror_lifecycle_runs`, `mirror_quota_reservations`, `collector_runs`, `lfs_snapshot_objects` |
| Snapshots | `snapshots`, `snapshot_artifacts`, `manifests`, `storage_locations` |
| Verification | `integrity_checks`, `restore_drills` |
| Replication | `replica_targets`, `replication_attempts`, `replica_placements` |
| Retention | `retention_policies`, `snapshot_pins`, `retention_evaluations`, `retention_candidates`, `tombstones`, `deletion_plans`, `physical_object_claims`, `deletion_stage_attempts`, `retention_audit` |
| Messages and events | `inbox`, `outbox`, `backup_policy_commands`, `events` |

## Targets and mirrors

- The only provider is `github`. A target is a `repository` or a `wiki`. A wiki has exactly one parent, and a
  parent has at most one wiki.
- A repository is unique by provider and external id.
- The mirror path is `mirrors/<2 characters>/<uuid>.git`, so no provider name or source URL can become a
  path. Mirror states are `absent`, `initializing`, `ready`, `degraded` and `quarantined`.
- A revision row keeps the correlation id as text and names the inbox source that delivered it. It holds the owner and
  the name of the repository together or neither of them, with the characters that the contract allows.
- `degraded_reason` is a failure class and exists only while the target is `degraded`.
- `target_work` has one row for each target and task, `mirror`, `verify`, `copy`, `drill` or
  `retention`: when it is due, who holds the lease until when, the failures in a row with their class and the time of the
  first one, and the subject of the [notification](notifications.md) that it belongs to.
- `target_users` holds personal data and only the current users of a target. `raised_alarms` holds personal data and only
  the subjects that a user heard of and that still last.

## Snapshots

- A snapshot names its mirror, the successful mirror run and its parent. Its only format is `git_bundle`.
- Snapshot states are `building`, `built`, `verifying`, `verified`, `offsite_uploading`, `offsite_verified`,
  `restore_testing`, `restorable`, `failed`, `quarantined`, `expired` and `deleted`.
- Artifact and manifest rows hold a BlobRef: owner, SHA-256, media type and byte length. A snapshot has one
  manifest, and a manifest belongs to one snapshot.

## Collectors

- `collector_runs` accepts `git_lfs` and `wiki` only. `releases` and `issues` are refused until a collector
  for them is approved and built.
- Outcomes are `complete`, `absent`, `incomplete` and `failed`. Only a wiki can be `absent`. `incomplete` and
  `failed` need a failure class. A complete LFS run needs the tool version and the aggregate digest.
- An LFS object is unique in its snapshot, and counts and sizes are not negative.
- The database does not compare the count or the digest of a complete run with the linked objects. Vault does
  that before it writes.

## Verification

- A report is `passed` without a failure class or `failed` with one, and holds its snapshot, manifest,
  stages and times. It cannot change, so a retry is a new report.
- A failed report and its event commit together, or neither commits. The report id is unique, so a
  replay of the same report fails and adds no second event.
- An index on the end of a drill serves the list of drills that a user reads.
- A restore drill row is refused unless the network was disabled and the live mirror was not accessed.

## Replication

- An attempt is `running`, `succeeded`, `failed` or `abandoned`. One artifact and target have at most one
  running attempt. A finished attempt cannot change.
- Success needs the remote digest and size, and `failed` or `abandoned` need a failure class.
- A placement is unique for an artifact and a target. It holds the object key, the first placement time, the
  last verification time and the last attempt. The key ends with `sha256/<2 hex>/<64 hex>`.

## Retention

- Policy bounds: minimum age 0 to 315360000 seconds, grace 1 to 315360000 seconds, and 1 to 1000000 kept
  restorable snapshots. Pin sources are `operator`, `user` and `replaced_history`.
- One target has one active tombstone, and one snapshot has one active deletion plan. The identity and the
  deadline of a plan never change.
- The database refuses these writes:

| SQLSTATE | Write |
| --- | --- |
| `VLT02` | An automatic plan for a pinned snapshot |
| `VLT03` | A deletion stage before the deadline of the plan |
| `VLT04` | A replica stage before the local stages, or a mirror stage without a tombstone or before the local stages |

- A plan cannot complete while a required stage has no terminal success.
- Indexes on target and time and on snapshot and time serve the audit. The snapshot, artifact and manifest
  rows and the whole audit stay after the bytes are deleted.

## Messages and events

- `outbox` and `inbox` are the tables of `ratatoskr-service-runtime`. A test compares them with the definition
  of that crate. Vault adds one check: the outbox accepts only the subjects
  `evt.vault.backup_policy.acknowledged.v1` and `evt.platform.notification.raised.v1`.
- The consumer name of an inbox row is the source of the delivery, for example `github-policy`.
- `events` holds the facts that Vault records and does not publish: `vault.target.state_changed.v1`,
  `vault.snapshot.verification_failed.v1` and `vault.restore.failed.v1`. The fleet has no contract and no
  broker right for them. The aggregate reference is text.
- `backup_policy_commands` holds the command id, the policy version, the outcome, the rejection code and the
  outbox id of the answer. A policy version has at most one accepted command.

## Append-only evidence

Triggers refuse an update and a delete on `integrity_checks`, `restore_drills`, `lfs_snapshot_objects`,
`collector_runs`, `retention_evaluations`, `retention_candidates`, `retention_audit`,
`backup_policy_commands` and `events`. Pins, tombstones, plans, claims, replication attempts and deletion
stages accept only the move to their next state, and no delete. For snapshots, artifacts and manifests there
is no trigger: Vault writes them once and later changes only the snapshot status.

Tests: `crates/persistence/tests/schema.rs`, `crates/persistence/tests/snapshots.rs`,
`crates/persistence/tests/replication.rs`, `crates/persistence/tests/restore_verification.rs`,
`crates/persistence/tests/lfs_collection.rs`, `crates/persistence/tests/wiki.rs`,
`crates/persistence/tests/retention.rs`, `crates/persistence/tests/policy_state.rs`.
