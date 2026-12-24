# LFS and wiki collection

How Vault preserves Git LFS objects and repository wikis, each with its own evidence. The [worker](worker.md) runs both.
The policy of GitHub asks for neither of them today.

## Git LFS

- Vault starts without a `git-lfs` binary. Only a target whose policy asks for LFS needs it.
- Known limit: LFS objects of a private repository cannot be fetched, because the credential goes to Git only.
- LFS runs only for a mirror operation whose request enables it, for the level `git_mirror_with_lfs`. Without
  it no Git LFS process starts, nothing is published, and the snapshot does not claim LFS.
- The order is: read the tool version, fetch all refs into the staging directory of the run, compare the
  staged size with the ceiling, list the referenced objects, check each object, publish.
- The list must be well formed, without duplicates, and at most `RATATOSKR__LFS__MAX_OBJECTS` long.
- The SHA-256 of each object must equal its lowercase object id. Otherwise nothing is published and no
  verified object is replaced.
- Published objects are content addressed. A retry can reuse them, but it always adds a new run.

A complete run records the sorted object set with digest and length, the total bytes, the tool version and one
aggregate digest over the sorted set. Two runs over the same content have the same set and the same digest. A
repository without LFS is complete with zero objects.

A failure is recorded as `failed` with one of these classes, and the target becomes `degraded`. It is never
reported as healthy, and no snapshot claims LFS.

| Class | Reason |
| --- | --- |
| `vault.storage.quota_exceeded` | The staged bytes are above the ceiling |
| `vault.lfs.incomplete` | An object is missing or corrupt, or the list is invalid |
| `vault.path.unsafe` | A path leaves its root |
| `vault.operation.interrupted` | The operation was cancelled |
| `vault.collector.unsupported` | The `LFS__` section is not configured |
| `vault.dependency.unavailable` | The configured LFS tool does not start, or a store is not available |
| `vault.remote.unavailable` | The source does not answer |

## Wikis

- When the policy asks for the wiki, Vault derives the wiki URL from the repository URL and probes it. It uses
  no metadata of the provider catalogue. [Git execution](git-execution.md) describes the probe.

| Probe result | Effect |
| --- | --- |
| Present | One child target of the kind `wiki`. A repeated discovery finds the same target |
| Confirmed absent | An `absent` run, and no target, mirror or snapshot |
| GitHub asks for a login, and the parent needed none | The same as confirmed absent: the wiki of a public repository is public |
| GitHub refuses the credential of the parent | A `failed` run with `vault.auth.required`, and no target. The wiki requirement is not met |
| Timeout, any other failure | The same with `vault.remote.unavailable` |

- A wiki target has its own mirror path, runs, quota, snapshots, verification and health.

## No other collector

- The registry of collectors is closed: `git_lfs` and `wiki`.
- Issues, releases, release assets, pull requests, discussions, settings or any other provider collector needs a
  separate decision of the owner. That decision defines its credential boundary, completeness, artifacts,
  quota, verification, restore or export evidence, and failures.
- A policy flag for a collector that does not exist is refused as unsupported. It starts no work, reads no
  credential and makes no network call.

Tests: `services/vault/tests/lfs_collection.rs`, `services/vault/tests/wiki.rs`,
`crates/persistence/tests/lfs_collection.rs`, `crates/persistence/tests/wiki.rs`,
`crates/core/tests/collectors.rs`.
