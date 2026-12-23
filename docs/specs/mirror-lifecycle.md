# Mirror lifecycle

How Vault creates and refreshes a bare Git mirror inside a storage budget, and what it records. The workflow
exists as a library with tests. The binary does not schedule it yet, so no enrolled target is mirrored today.

## Clone and fetch

- A `requested` target gets a new bare mirror. A target in `ready`, `degraded` or `healthy` with a mirror is
  fetched into that mirror, and never gets a second one.
- The path is `mirrors/<2 hex>/<target uuid>.git` under the mirror root. It comes only from the target id.
- The clone runs in `runs/<run id>/mirror.git` under the work root. After the checks, a rename publishes it.
- Success leaves the target in `ready`. It never makes the target `healthy`: snapshot and verification come
  later.
- One target has one operation at a time, and at most four operations run together, clones and fetches of
  repositories and wikis. The next one waits and starts no Git process.
- A Git command has a deadline of 1 minute and may write at most 64 KiB to each output stream.

## Storage budget

- Before Git starts, Vault reserves space under both the per-mirror and the global limit. With LFS, the
  reservation also includes the staging ceiling of LFS.
- When a reservation does not fit, the run ends as `quota_refused`, the target becomes `degraded`, no Git
  process starts, and no mirror directory appears. The run does not say which of the two limits refused it.
- Vault never prunes, deletes or evicts another mirror to make space. Every existing mirror and verified
  artifact stays unchanged.
- The terminal run row and the release of the reservation commit together.

## Cancellation

- A run accepts a cancellation. It ends as `interrupted`, never as a success, the target becomes `degraded`,
  and the reservation is released.
- A cancelled clone removes its staging directory and publishes nothing. Its checkpoint is `clone_pending`.
- A cancelled fetch keeps the earlier valid mirror. Its checkpoint is `fetch_pending`, and the next
  reconciliation fetches into the same mirror.
- Known limit: a cancellation during the LFS phase takes effect only after the running LFS command ends.

## Checks after each operation

- Vault runs a full `git fsck` and counts refs and objects. Zero refs or zero objects count as a failure.
- A pass records the kind of operation, the object count, the bytes and the integrity result.
- A failure ends the run as `integrity_failed` with diagnostics and makes the target `degraded`. The last
  successful size and fetch time stay.
- A successful run is the input of a [snapshot](snapshot-bundles.md). The snapshot reads the mirror and never
  changes the run. When the snapshot fails, the run stays valid and the target gets no better status.

## LFS and wikis

- [LFS](lfs-wiki-collection.md) work is part of the mirror operation. The staged bytes are checked against the
  ceiling before anything is published. An overrun is recorded, degrades the target and removes only the
  staging directory of the run.
- A wiki is a target of its own. It uses the same limits, checks and paths, and never changes the mirror of its
  parent or uses the parent's display name.

Tests: `services/vault/tests/mirror_lifecycle.rs`, `crates/persistence/tests/mirror_lifecycle.rs`,
`crates/core/tests/mirror.rs`.
