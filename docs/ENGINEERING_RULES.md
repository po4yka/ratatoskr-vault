# Vault engineering rules

This file holds the detailed rules that `AGENTS.md` points to. Read the section for the subsystem
you change. The numbered invariants in `AGENTS.md` apply everywhere and are not repeated here.

## Reconciliation and scheduling

- The preservation levels are `none`, `metadata_only`, `git_mirror`, `git_mirror_with_lfs` and
  `complete_archive`. A policy may also carry `pinned`, a retention policy, wiki, releases or
  issues, an offsite requirement, and a schedule or freshness target.
- Persist the desired-state version and the correlation and idempotency metadata. Reconciliation is
  repeatable, and each state transition is explicit, durable and idempotent.
- A target is healthy only when every required part of its policy is verified. It may stay available
  from a prior verified snapshot while a new run is degraded.
- A retry does not create an ambiguous duplicate artifact. Failed verification does not become
  success through a metadata edit. Terminal evidence is immutable.
- Cancellation leaves a state that can be diagnosed and removes only the temporary resources that
  the run owns.
- Bound concurrency globally and per host or source, and serialize conflicting operations on one
  target.
- A long operation renews its lease. A crashed worker can be recovered or reaped safely.
- Give backpressure; do not start an unbounded number of Git processes.
- A scheduler requests work. Vault decides when it runs, how it retries and which provider limits
  apply.

## Git execution

- Use the system Git CLI with a direct argument API. Do not replace the primary path with `libgit2`
  for purity: another implementation must first prove equal refs, bundle, LFS, verification and
  restore behaviour.
- Allowlist binaries and subcommands, pass each argument as its own value, and set the working
  directory. A new command is a typed operation, not a string from a user.
- Limit the number of processes, wall-clock time, CPU, memory, disk and output. The CPU and memory
  limits and the dedicated unprivileged user belong to the deployment.
- Capture bounded stdout and stderr with structured exit diagnostics, and redact them before a user
  sees them.
- Validate each path at the time of use.
- Do not run a hook, a script, a build tool or any other program that the repository provides.
- Treat symlinks, alternates, submodules, worktrees, hooks, config includes and external filters as
  hostile. Do not run clean or smudge filters.
- Disable a credential helper that can expose an unrelated secret.
- Restrict network egress to the source and off-host endpoints that the operation needs.
- Staging and restore tests use isolated temporary roots, and repository content cannot leave its
  storage quota.
- Git, archive, release, issue and LFS metadata are untrusted strings.
- Never put a credential into a remote URL. Do not keep a short-lived token longer than its
  operation.
- Separate the identities of the service, the worker and the restore test where that is practical.

`DEVELOPMENT.md` lists the command surface and the constructed environment.

## Mirrors

A mirror run leaves evidence for each step: create or adopt the mirror; configure the expected
remote; fetch the intended refs; prune only as the mirror policy says; record refs, object
statistics and source metadata; run the integrity checks.

Adoption of an existing mirror validates its identity, remote, ownership, layout and integrity
before the mirror becomes trusted state.

## Snapshots and manifests

- An artifact name or key is content-addressed or otherwise collision-safe, and hashes are computed
  while streaming where that is practical.
- Record tool versions and command outcomes.
- Full snapshots stay the default until measured storage pressure justifies incremental chains. An
  incremental bundle records its prerequisite chain, and a test restores the complete chain.
- A bundle is created from the intended refs (`--all` for a full snapshot), and `git bundle verify`
  runs on it. Record prerequisites, refs, object counts, size and hash. Verify the artifact again
  after an off-host transfer.
- A restore test clones or fetches from the bundle in an isolated destination and compares the refs.
- A manifest records, where it applies: target and provider repository IDs; observed source
  identity; policy version; created and completed times; Git and LFS versions; ref-set digest and
  expected refs; artifact hash, size, object count and storage reference; LFS, wiki and collector
  inclusion with results; the `fsck`, bundle, off-host and restore-drill results; correlation IDs;
  the manifest schema version.

## LFS and collectors

- Git objects and Git LFS are separate layers. When policy includes LFS, detect it through safe
  repository metadata, run `git lfs fetch --all` in confinement, and record the client version,
  object count, total bytes, missing or corrupt objects and artifact references.
- Store and verify the LFS objects, and test a restore that uses them. A target with only pointer
  files is not healthy under `git_mirror_with_lfs`.
- A complete archive is a set of collectors: Git refs, LFS, wiki, releases and assets, issues and
  comments, pull requests, discussions, repository settings. Each has its own contract,
  authentication, completeness, artifact, verification and retention status.
- A provider-API collector gets its credential through a narrow secure mechanism. It does not reuse
  the catalog's credential.

## Restore drills

- Verify the artifact hash before use, and rebuild the repository by the documented procedure.
- Verify the expected refs and the object connectivity, and the LFS objects and other collectors
  when the policy requires them.
- Produce bounded logs and a durable result. Remove the temporary data without touching the source
  snapshot.
- Run drills periodically, after a material tool or format change, and before anyone calls a new
  backup implementation production-ready.

## Retention and deletion

The order is: the policy becomes inactive; a tombstone starts with its grace deadline; retention is
evaluated and required verified snapshots stay; eligibility is explicit; deletion runs in stages;
the result is verified and audited.

- Retention reads the policy and the verified snapshot state, not only the time of the last fetch.
- Deletion is idempotent, authorized and auditable, and it can be reversed inside the grace window.
- Cleanup never follows an untrusted symlink or path.
- Audit each destructive retention action.

`README.md` (Retention and deletion) gives the default numbers and the stages.

## Storage

- Storage uses a narrow interface and stable blob references. The local filesystem and the
  S3-compatible store are separate adapters.
- A write is atomic or is published after it is verified. A read verifies identity and hash where
  that applies. A multipart or resumable upload keeps its final integrity evidence.
- A storage key never holds an unchecked repository name or a secret, and access has the least
  privilege.
- Restrict the filesystem permissions of mirrors and artifacts.
- A bucket lifecycle rule must not delete an artifact before Vault's retention allows it.
- Do not assume that a read right after a write is consistent.

## Persistence and messages

- A change to how an artifact is read needs a compatibility decision for existing manifests and a
  restore test.
- Use a transactional outbox, inbox deduplication, and correlation and causation IDs.
- Audit credential changes.
- A payload carries references and hashes, never credentials or repository contents. `schema.sql`
  holds the closed list of event types.

## Telemetry

Telemetry covers, where the behaviour exists: state transitions of targets, runs and snapshots; the
duration of clone, fetch, snapshot, verification and restore; bytes, objects, refs and LFS counts;
Git exit and failure classes; disk use, reservations and quota pressure; leases and queue lag;
off-host upload and verification; restore success rate and the age of the last successful drill;
retention and deletion.

Correlation and target IDs are allowed. Credentials and private names never enter a metric label. A
log helps diagnosis; it is not the source of verified state.

## Tests

`TESTING.md` lists the required scenarios. In addition:

- Cover shell-injection resistance of command construction, idempotency of the target and snapshot
  state machines, lease and crash recovery, adoption and remote validation, ref completeness and
  prune policy, atomic publication, a restore without source access, and compatibility of existing
  manifests.
- Use synthetic repositories and local fixture servers. A normal test never uses a personal or
  production repository or credential.

## Pull requests

- Keep a destructive retention change apart from an unrelated refactor.
- A backup-format or Git-command change includes restore evidence.
- State the effect on resources, storage and credentials, the security assumptions and the failure
  modes.
- Do not add star, list or catalog logic.
- Do not commit a mirror, a bundle, private repository data or a production manifest.
- Update `README.md` and the ADRs when verification, retention or ownership changes.
