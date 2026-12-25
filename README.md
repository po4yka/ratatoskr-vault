# Ratatoskr Vault

`ratatoskr-vault` is the durable backup and restore bounded context for Ratatoskr. It converges desired repository-backup policies into verified Git mirrors, immutable snapshots, content manifests, off-host copies, and repeatable restore drills.

> **Status:** preservation through Git LFS and wiki sibling targets is implemented. A healthy bare
> mirror produces an all-ref bundle and signed content-addressed manifest; LFS-enabled targets add
> verified objects, and restore drills reconstruct them without source or live-mirror access.
> The process consumes the backup policy and works through its targets: clone, fetch, snapshot,
> check, S3 copy and restore drill ([docs/specs/worker.md](docs/specs/worker.md)). The worker
> also deletes old snapshots ([docs/specs/retention-deletion.md](docs/specs/retention-deletion.md)), and never a mirror.
> A failing backup raises a notification ([docs/specs/notifications.md](docs/specs/notifications.md)),
> and a user reads the own mirrors and drills below `/v1/vault` ([docs/specs/read-routes.md](docs/specs/read-routes.md)).
> Provider-API auxiliary collectors remain approval-gated and absent.

> [!IMPORTANT]
> **Ratatoskr is in development.** No database holds data that has to survive a schema change.
> While this status holds, these two rules replace what the documents below plan:
>
> - the API and the database keep their first version. There is no `v2` and no later major
>   version.
> - the database has no migrations. One schema definition exists, and a schema change edits it in
>   place.
>
> Only the repository owner changes this status.

## Role in Ratatoskr

GitHub Catalog decides **what should be preserved**. Git Vault proves **what has actually been preserved and can be restored**.

Vault owns:

- Git mirror enrollment and lifecycle;
- initial clone and periodic fetch;
- all-ref preservation;
- Git LFS collection where requested;
- immutable bundle or archive snapshots;
- cryptographic manifests;
- filesystem and off-host BlobStore placement;
- integrity verification;
- retention, tombstones, and pruning;
- restore drills and recovery reporting;
- operational health and storage metrics.

Vault does not own GitHub stars, star lists, repository analysis, or user-facing catalog semantics. It consumes desired-state contracts from `ratatoskr-github` and reports actual state through versioned events.

## Desired state and actual state

A backup target arrives as a policy such as:

```text
none
metadata_only
git_mirror
git_mirror_with_lfs
complete_archive
```

Additional attributes may include:

```text
pinned
retention_policy
include_wiki
include_releases
include_issues
```

Vault independently reconciles that policy with actual storage. A successful policy write does not imply that a mirror or off-host snapshot already exists; clients inspect convergence and verification state separately.

## Target state machine

Target states:

```text
requested
cloning
ready
fetching
snapshotting
verifying
healthy
degraded
paused
excluded
deleting
deleted
```

Every transition is explicit and auditable. Retry attempts, backoff, last successful fetch, last verified snapshot, and last restore drill are stored independently rather than inferred from nullable fields.

## Git execution model

Implemented in `crates/gitrunner` (`ratatoskr-vault-gitrunner`). The primary implementation uses the system Git CLI through `tokio::process::Command` rather than reimplementing backup semantics in an embedded Git library.

Execution requirements, and where each one lives today:

- no shell interpolation — structural: operations are typed argument vectors; there is no shell on the path from intent to `exec`;
- allowlisted commands and arguments — a closed `Subcommand` enum gates every spawn before any process starts;
- sanitized environment — children receive a constructed environment (no inheritance), with system/global Git configuration excluded;
- dedicated Unix user — deployment concern (container/user isolation), outside the library's scope;
- disabled hooks and user-level Git configuration — `-c core.hooksPath=/dev/null` plus `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_SYSTEM=/dev/null`;
- bounded wall-clock time — per-invocation deadline; overruns SIGKILL the child's whole process group through safe `nix` wrappers;
- process-group cancellation — every child leads its own process group (`process_group(0)`), armed with a kill-on-drop guard;
- finite per-mirror and global byte reservations — an over-budget clone/fetch is refused and
  marked degraded; Vault never silently prunes a mirror to make room;
- four shared clone/fetch permits — matched to the target host's four CPU cores;
- path canonicalization and root confinement — canonicalize-at-use validation against Vault-owned roots; intermediate symlinks leaving a root are refused; mirror paths derive from internal identifiers only;
- structured stdout/stderr capture with secret redaction — per-stream caps with overflow kills, and captured output scanned against active credential material before it leaves the runner.

Source URLs are validated before use: only `https` and `file` transports are allowed, and option-shaped strings (leading `-`) are refused. Credentials reach Git exclusively through the Git credential-helper contract: the service binary itself, which Git starts as `ratatoskr-vault git-credential`, reads an owner-only secret file inside an owner-only run directory; secrets never appear in argv or environment, and are deleted when the operation ends.

A typical mirror lifecycle uses:

```text
git clone --mirror
git remote update --prune
git fsck --full
git bundle create --all
git bundle verify
```

The lifecycle uses clone-mirror, fetch-all, fsck-full, rev-list, and show-ref. A clone publishes by
atomic rename only after fsck, refs, and object-count checks pass. A cancelled clone removes only
its run-owned staging directory; a cancelled fetch leaves the prior bare mirror intact and records
a `fetch_pending` checkpoint for the normal next fetch. A failing fsck surfaces as a typed
integrity failure and degrades the target without replacing the prior successful observation.

Git LFS is collected explicitly when policy requires it. An ordinary Git mirror or bundle must not be mislabeled as a complete LFS backup.

## Snapshot architecture

The recommended initial strategy favors full, immutable snapshots over complex incremental chains:

1. update the bare mirror;
2. verify the object database;
3. capture all refs;
4. create a portable snapshot;
5. calculate cryptographic hashes;
6. write a manifest;
7. upload to the configured BlobStore;
8. verify the uploaded artifact;
9. periodically restore into an isolated temporary repository.

Incremental bundles may be introduced only after measured storage pressure justifies the additional restore complexity.

### Snapshot manifest

```json
{
  "repository_id": "github:123456",
  "source_url": "https://github.com/owner/repository",
  "created_at": "2026-08-17T10:00:00Z",
  "git_version": "...",
  "refs_hash": "...",
  "artifact_sha256": "...",
  "artifact_size": 123456789,
  "object_count": 12345,
  "includes_lfs": true,
  "includes_wiki": false,
  "fsck_result": "ok",
  "bundle_verify_result": "ok",
  "restore_result": "ok"
}
```

A backup is not considered healthy merely because `git fetch` returned zero. The latest required artifact must exist, match its manifest, pass format verification, and satisfy the configured restore policy.

## Complete archive collectors

`complete_archive` is a policy composition rather than one Git command. Depending on configuration it may preserve:

- Git refs and object history;
- Git LFS objects;
- repository wiki as a separate Git repository;
- releases and release assets;
- issues and comments;
- pull-request metadata;
- discussions;
- selected repository settings;
- portable metadata exports.

Each collector records independent completeness and warning status. Partial success is preserved honestly; a missing release asset does not erase a successfully verified Git snapshot.

## Data ownership

Vault owns a `git_vault.*` PostgreSQL schema. `schema.sql` creates these tables:

```text
targets
desired_state_revisions
mirrors
sync_runs
mirror_lifecycle_runs
mirror_quota_reservations
snapshots
snapshot_artifacts
lfs_snapshot_objects
manifests
integrity_checks
restore_drills
retention_policies
snapshot_pins
retention_evaluations
retention_candidates
tombstones
deletion_plans
physical_object_claims
retention_audit
storage_locations
replica_targets
replication_attempts
replica_placements
deletion_stage_attempts
collector_runs
events
outbox
backup_policy_commands
inbox
```

Large mirrors live on a dedicated filesystem volume. Immutable snapshots and manifests use the shared content-addressed BlobStore under Vault-owned references. Database records never act as a substitute for checking that an artifact exists and verifies.

## Storage backends

Initial backends:

- local filesystem for active bare mirrors;
- local content-addressed BlobStore for snapshots;
- S3-compatible storage for off-host copies.

The implemented S3 adapter uses explicit endpoint/bucket/region configuration and environment-only
credentials, path-style content-derived keys, bounded multipart PUT, and size/SHA-256 verification of
the whole object, read back in ranges. Required replica convergence is tracked separately from
immutable local verification; an outage degrades off-host health without blocking local snapshot,
verification, or restore work.
The worker bounds admitted items, aggregate bytes, concurrency, request time, and recoverable leases.
Vault can delete an exact persisted replica key only through an authorized retention plan and
proves absence after DELETE. It still does not configure bucket lifecycle rules.

Future adapters may include immutable or WORM storage. Every backend reports integrity, capacity, latency, and reachability separately.

## Retention and deletion

An upstream unstar does not automatically destroy a backup.

```text
unstar observed
  -> desired policy reevaluated
  -> target becomes inactive when appropriate
  -> tombstone/excluded state with a fixed grace deadline
  -> verified snapshots retained
  -> local deletion and absence proof
  -> confined mirror deletion and absence proof for tombstoned targets
  -> per-replica deletion and absence proof
  -> audit/manifests retained after bytes are gone
```

Target `pinned=true` blocks automatic withdrawal. Snapshot pins are durable, source-scoped
`operator` or `user` records; either source exempts the snapshot from scheduled retention, quota
pressure, tombstoned deletion, and stage claims until that exact pin is revoked.

The default policy keeps the newest two restorable snapshots per mirror, applies a one-day
minimum-age floor, and gives every deletion intent a fixed seven-day grace window. A target that left
the policy has a fixed 30-day grace, and nothing runs its deletion yet. Persisted policy
bounds are keep-N `1..=1,000,000`, age `0..=315,360,000` seconds, and grace
`1..=315,360,000` seconds. UUID tie-breakers make equal-timestamp selection deterministic, and the
last restorable snapshot is never routine cleanup. Quota pressure consumes only already
grace-complete plans: ordinary eligible snapshots first, then inactive-target snapshots; if those
bytes are insufficient, allocation is refused. It never overrides pins, age/keep floors, or grace.

Physical deletion is multi-stage:

1. append the evaluation, candidate reason, tombstoned intent, and immutable `not_before`;
2. recheck database time, governing policy, pins, and shared physical references at claim time;
3. delete each unshared digest-derived local regular file and verify absence;
4. for tombstoned targets, delete the confined persisted mirror directory and verify absence;
5. only after local and required mirror evidence is terminal, delete each exact persisted replica
   key and verify absence;
6. retain snapshot/manifests, tombstone, plan, attempts, failures, and audit projections;
7. mark snapshot and, when all target work completed, target `deleted`.

To halt deletion, stop the retention worker/admission path; owned leases expire and are journaled
as abandoned before recovery. A newer active policy may cancel a tombstone only before any physical
stage starts. Rollback cannot recreate bytes already verified absent: recover them from another
retained/shared snapshot or independently verified replica, record the new evidence, then resume.
This feature adds database evidence and reclaims artifact bytes; it introduces no credential type
or secret persistence and reuses the existing narrowly scoped replica credentials.

## Restore drills

Restore is a first-class scheduled operation, not a manual emergency-only script.

A current local- or replica-bundle drill:

- reads the selected snapshot only through its immutable stored BlobRefs;
- verifies SHA-256, the Ed25519 manifest signature, and the bounded parent digest chain;
- runs typed local-only `git bundle verify` and fetch operations;
- reconstructs an empty bare repository in a UUID-owned scratch directory;
- verify expected refs;
- run `git fsck` on the restored repository;
- records complete terminal evidence before removing the owned scratch directory.

Replica-preferred and replica-required drills select only complete, fresh placement sets. Remote
manifest and bundle bytes are downloaded into create-new UUID-owned scratch files and re-hashed
before any network-disabled Git stage; the terminal report records the actual source target.

It never checks out or executes repository code, accepts no network URL, and denies live-mirror
paths before spawning Git. For an LFS manifest it also verifies every stored object, reconstructs
the standard bare LFS object layout, and records exact count/bytes/aggregate proof.

The system reports restore age and failure state separately from fetch age.

## Commands and events

Expected contracts include:

```text
vault.target.desired.v1
vault.target.reconcile_requested.v1
vault.mirror.updated.v1
vault.snapshot.created.v1
vault.snapshot.verified.v1
vault.snapshot.verification_failed.v1
vault.restore_drill.requested.v1
vault.restore.failed.v1
vault.target.degraded.v1
vault.target.excluded.v1
```

Commands and events are idempotent. A duplicate desired-state event reconciles the same target rather than enrolling a second mirror.

## Failure handling

Failures are classified as:

- authentication or authorization;
- repository unavailable or deleted;
- rate-limited;
- transient network;
- storage capacity;
- local filesystem corruption;
- Git object corruption;
- LFS incomplete;
- snapshot upload or verification failure;
- restore failure;
- unsafe path or policy rejection.

Per-target retries use bounded exponential backoff and circuit breaking. One damaged repository never aborts the entire reconciliation run.

## Security invariants

1. Git commands execute without a shell under a dedicated identity.
2. Hooks and untrusted repository configuration are not executed.
3. All paths must resolve inside configured storage roots.
4. Provider credentials are supplied only for the scoped operation and never persisted in command output.
5. Snapshot manifests and hashes are immutable evidence.
6. `pinned` targets are never automatically pruned.
7. Off-host storage credentials remain inside Vault.
8. Restore drills use isolated disposable directories.
9. A successful fetch cannot overwrite evidence of an unverified or failed snapshot.
10. Deletion requires explicit policy convergence and a retained audit trail.

## Observability

The operator listener exports `vault_build_info` and `vault_readiness`, and `vault_outbox_undeliverable`
counts the messages that the relay gave up. `crates/telemetry/src/metrics.rs` defines every
instrument name, also those of the replication, collector and retention components.

Replication, LFS/wiki collector, and retention telemetry uses only internal target ids plus closed
collector/decision/stage/outcome/failure labels; repository names, digests, replica keys, remote
URLs, and credentials are never metric labels.

Future target, operation, attempt, command, storage, and result spans will include their identifiers
and classifications, but never embedded credentials. The implemented foundation currently records
process lifecycle and startup or shutdown context.

## Non-goals

- GitHub OAuth, stars, lists, or catalog UI.
- Repository LLM analysis or semantic search.
- General-purpose arbitrary shell execution.
- Treating a local bare mirror as sufficient disaster recovery.
- Automatic deletion immediately after upstream removal.
- Claiming complete GitHub backup when only Git objects were preserved.

## Auxiliary collector approval gate

LFS and the Git wiki sibling are implemented. Releases/assets and issues/comments are not: adding
either requires an explicit owner approval naming that one collector and its policy input,
least-privilege credential, completeness/cursor contract, quota/rate limit, immutable artifact and
manifest evidence, verification/export procedure, retention/off-host behavior, failure health
semantics, hostile fixtures, and rollout/rollback. Existing provider credentials and
`complete_archive` do not imply approval, and unsupported requests execute no provider API work.

## Implementation plan

The authoritative sequence is [`docs/IMPLEMENTATION_PLAN.md`](docs/IMPLEMENTATION_PLAN.md). Items
1–9 are implemented; item 10 remains planned.

## Deployment

Vault connects to the one database of the deployment target, `ratatoskr`, as its own role, `ratatoskr_vault`, and owns the schema `git_vault` in it. Provisioning order on the host: Platform's `deploy/postgres/01-database-and-roles.sql` creates the database; a PostgreSQL administrator then runs this repository's `deploy/postgres/role.sql` (it creates the role without a password and grants `connect` and `create` on `ratatoskr`; the password is set separately with `\password ratatoskr_vault`); `deploy/systemd/vault.conf.example` names the resulting URL, `postgres://ratatoskr_vault:CHANGE-ME@127.0.0.1:5432/ratatoskr`, and the nkey seed `/etc/ratatoskr/vault.nkey`. `deploy/systemd/ratatoskr-vault.service` is the unit and `deploy/sysusers.d/ratatoskr-vault.conf` declares its user. The first start applies `schema.sql` to the database because `git_vault` does not exist yet, and a later start finds the schema and leaves it alone. The `compose.yaml` of this repository, `.env.example` and the examples in `DEVELOPMENT.md` use their own development database `vault` with the role `vault`; that is a development convenience and not the deployment shape.

CI publishes the binary for each commit on `main` as `ghcr.io/po4yka/ratatoskr-vault:sha-<full commit SHA>`, for `linux/arm64` and glibc 2.36. [Service runtime](docs/specs/service-runtime.md#release-artifact) says what the host needs. Verify the artifact before you install it:

```bash
commit=<full commit SHA>
image=ghcr.io/po4yka/ratatoskr-vault:sha-$commit
gh attestation verify "oci://$image" --repo po4yka/ratatoskr-vault --source-digest "$commit" \
  --signer-workflow po4yka/ratatoskr-workspace/.github/workflows/reusable-release-artifact.yml
oras pull "$image" --output artifact
(cd artifact && sha256sum --check SHA256SUMS)
```

On the bus the service connects with the inbox prefix `_INBOX_vault`, and `deploy/nats/identity.conf` (the copy of its stanza in the reviewed ACL) lets it subscribe to `_INBOX_vault.>` only. A Vault build and an ACL that disagree on the prefix cannot complete JetStream requests: the call times out, so NATS is reloaded and the services of one snapshot are deployed together.

## Workspace integration

`ratatoskr-workspace` pins Vault (`workspace.toml`, `workspace.lock`) and declares its dependencies: the Contracts backup and blob-transfer contracts, Platform, and GitHub, whose desired backup policy command Vault consumes and whose policy acknowledgement Vault publishes. The workspace harness checks several facts about this repository on every run: the operator listener port 9570 against the port table, the byte equality of `deploy/nats/identity.conf` with the VAULT stanza of Platform's reviewed NATS ACL, and the Edge-provisioned durable `ratatoskr_vault_backup_policy` against the durable table. The read routes of the domain API listen on port 8093 for Edge. The port table and the harness of the workspace still say that this port has no listener, until the workspace records the change.

The evidence that the policy lane works is Vault's own tests: a real `nats-server` that enforces the VAULT stanza and a disposable PostgreSQL database run the shipped lane from command to published acknowledgement (`services/vault/tests/authorized_bus.rs`, `policy_bus.rs`, `policy_bus_process.rs`). No composed GitHub-to-Vault integration profile exists under the workspace `integration/` directory, and the native smoke of changeset XR-021 did not report a result for the GitHub flow, so the hop from a running GitHub service to a running Vault has not been exercised end to end. Future system integration tests must include real temporary repositories, corruption fixtures, off-host emulation, and verified restore scenarios. Vault runs without a bus, and then needs neither Edge nor GitHub; with a bus configured it is not ready until Edge has provisioned the durable.

## Project status

Implemented so far: items 1–9, including explicitly enabled Git LFS object preservation in signed
manifests and restore drills, off-host LFS artifact inventory, and independently mirrored wiki
sibling targets. Verification and replication scheduling are deterministic and budget-aware;
retention is deterministic, pin-aware, grace-bounded, local-first, and fully journaled. Terminal
reports are append-only and alert-worthy failure facts are recorded in `git_vault.events`. The
repository gate is `.github/workflows/ci.yml`; `DEVELOPMENT.md` documents the identical command list.

Not yet implemented: provider-API auxiliary collectors (none approved), legacy adoption (10),
provider bucket-policy/lifecycle automation, and publishing any fact other than the
backup-policy acknowledgement and the notification of a user (`vault.target.state_changed.v1` and the alert facts stay in
`git_vault.events` until their subjects and ACL entries exist). No code claims those
capabilities.

The policy lane is implemented (the contract is XR-021 CONTRACTS.md sections S01 to S04 and S09):
`policy_feed` maps the whole-catalog `DesiredBackupPolicy` to desired-state deliveries, the consumer
in `services/vault/src/policy_bus` verifies the Edge-provisioned durable
`ratatoskr_vault_backup_policy`, a command ledger makes a redelivery a no-op, and an ack-gated relay
publishes exactly one `vault.backup_policy.acknowledged.v1` per policy version. The bus identity is
`deploy/nats/identity.conf`; its nkey seed is `/etc/ratatoskr/vault.nkey`, named by
`RATATOSKR__BUS__NKEY_SEED_PATH`. `deploy/systemd/vault.conf.example` also holds the storage settings
of the worker.
