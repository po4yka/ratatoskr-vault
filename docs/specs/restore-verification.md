# Restore verification

How Vault proves again and again that a stored [snapshot](snapshot-bundles.md) is intact and can restore the
exact refs. The workflow exists as a library with tests, and the binary does not schedule it yet.

## Verification of stored bytes

- Vault reads the manifest, every bundle and every LFS object again and compares SHA-256 and length. It checks
  the signature against the configured trusted keys and follows every parent manifest to the first one.
- A missing artifact, a wrong digest or size, a wrong signature or a broken parent link gives a failed report.
  It never leads to a restore drill.
- Verification changes no stored byte and no earlier evidence.

## Restore drill

- A drill starts only after the verification passed, and it uses only stored artifacts: the live mirror and
  the source can be gone.
- It works in a new, empty directory under the scratch root. The cleanup removes only the directory of the
  drill.
- The scratch root, the mirror root and the artifact root must not contain each other. The mirror root is a
  denied root of the [Git runner](git-execution.md), so an operand inside it is refused before a process
  starts and the drill fails as `isolation_failed`.
- Git has no network transport. The stages are `init`, `bundle_verify`, `fetch`, `fsck`, `show_ref` and
  `ref_compare`. The restored refs, names and object ids, must equal the signed manifest exactly.
- Each Git command has a deadline. Planned: a time limit for the whole drill,
  `RATATOSKR__VERIFICATION__PER_DRILL_TIMEOUT_SECONDS`. Today the setting is validated and not applied.

### LFS

- With LFS evidence in the manifest, the drill checks the digest and size of every stored object and builds the
  standard LFS object layout in the restored repository. It needs no checkout, smudge filter, remote or
  `HEAD`.
- An object that is missing, truncated or wrong fails the drill as `lfs_invalid`. The drill never asks the
  source or the live mirror for it.
- Planned: the observed count, total bytes and aggregate digest come from the restored files. Today Vault
  verifies each stored object before the copy and takes these three values from the manifest.

### Source of the bytes

- The source is chosen by a policy: local only, replica preferred, or replica required. A replica counts only
  when it has a verified placement for every needed artifact and its oldest verification is recent enough. The
  newest one wins.
- With "replica required" there is no fallback to local bytes. Without a suitable replica the choice fails.
- A replica drill first downloads the manifest, the bundles and the LFS objects into the scratch directory
  and verifies each one. Git work begins after that.
- Planned: the scheduled run uses this choice. Today it always drills from local bytes.

## Reports

- Every verification and every drill adds one report that never changes. A retry adds a new report, and a
  failed one can never become a pass.
- A report holds its id, the snapshot, the manifest, the start and end times, the total time, each stage with
  its result and time, and the outcome. A verification adds the checked artifacts and the expected ref count
  and digest. A drill adds the source, the replica target, and the expected and observed ref counts and
  digests.
- A drill of an LFS snapshot also holds the expected and observed object count, total bytes and aggregate
  digest, and whether the layout was restored.

| Failure class | Meaning |
| --- | --- |
| `hash_mismatch` | Stored or downloaded bytes differ from their reference |
| `manifest_invalid` | The manifest or its chain is missing, malformed or not trusted |
| `bundle_invalid` | Git rejects the bundle or fails in a restore stage |
| `isolation_failed` | A path would leave the drill area or enter a denied root |
| `ref_mismatch` | The restored refs differ from the manifest |
| `replica_unavailable` | The replica cannot supply the bytes |
| `lfs_invalid` | An LFS object is missing or wrong |

A failed report commits together with one outbox event: `vault.snapshot.verification_failed.v1` or
`vault.restore.failed.v1`. The event carries the report id, the snapshot, the manifest digest and the failure
class. The [relay](backup-policy-lane.md) does not publish these events today.

## Schedule

- A snapshot is due when its last successful verification or drill is older than the configured frequency, or
  when there is none. The oldest or missing evidence comes first.
- One pass admits at most the smaller of the sample size and the concurrency limit, and only while the bundle
  sizes fit the scratch-byte budget. It runs the admitted work one after another, and a failure does not stop
  the rest.
- The rest is reported as deferred, with the reason capacity or scratch budget. It stays due, and none of its
  artifacts is opened.

Tests: `services/vault/tests/restore_verification.rs`, `crates/persistence/tests/restore_verification.rs`.
