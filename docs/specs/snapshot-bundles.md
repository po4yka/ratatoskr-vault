# Snapshot bundles

A snapshot is an immutable Git bundle with a signed manifest, taken from one checked state of a mirror. It is
the portable proof that Vault preserved the history. The workflow exists as a library with tests, and the
binary does not schedule it yet.

## Creation

- The source is a mirror that is `ready` with a passed integrity check, together with a successful
  [mirror run](mirror-lifecycle.md) of the same target. A changed or unhealthy mirror cannot stand for that
  run.
- The bundle contains every ref of the mirror, including refs that are neither branches nor tags.
- The bundle must not be empty or larger than the configured byte limit. Refs with control characters or
  duplicate names stop the snapshot.
- The order is: LFS objects, bundle, manifest, database row. A failure can leave unreferenced bytes that a
  retry can reuse, but never a claimed snapshot.
- The new row has the state `built` and names its mirror, its mirror run, its parent and its artifacts. A
  repeated request adds a new snapshot and rewrites no earlier row.

## Blob store

- Every file has a BlobRef: the owner `ratatoskr-vault`, SHA-256, media type and byte length. Media types are
  `application/vnd.git.bundle`, `application/json` for the manifest, and `application/octet-stream` for an
  LFS object.
- The digest is the address. The store writes a temporary file and publishes it atomically.
- Published bytes are never overwritten. Different bytes for an existing digest are refused, and identical
  bytes return the same BlobRef.

## Manifest

The manifest is JSON with `schema_version` 1:

| Field | Content |
| --- | --- |
| `refs`, `ref_set_sha256` | Every ref name with its object id, sorted by name, and the digest of that list |
| `bundles` | The BlobRef of each bundle |
| `parent_manifest` | The BlobRef of the previous manifest of this target and mirror, if there is one |
| `generator_version`, `created_at` | The Vault version, and the UTC time in seconds |
| `lfs` | The LFS evidence, only when LFS is complete |
| `signing_key_id`, `signature` | The SHA-256 of the public key, and an Ed25519 signature over the canonical unsigned bytes |

- The manifest is a content-addressed blob too, and it never changes. Results of verification and restore are
  separate append-only reports and are never written into it.
- The parent links form a chain. The check resolves each parent by its digest and verifies its signature
  against the trusted keys, down to the first manifest. It refuses an unknown key, a wrong signature, a
  missing parent, a cycle, and a chain above the depth limit.

## LFS evidence

- The `lfs` section holds the tool version, the total bytes, one entry for each object with its lowercase
  SHA-256 id, size and BlobRef, and one aggregate digest. Objects are sorted, so the order of collection
  changes neither the digest nor the signed bytes.
- `includes_lfs` in the database is true exactly when the manifest has this section. A Git bundle alone never
  counts as LFS. If one object has no verified bytes, no manifest with an LFS section is published, and the
  earlier snapshot stays unchanged.

## What counts as proof

- A stored snapshot is verified only after the digest, the size, the signature and the chain pass. A restore
  passes only after Git verifies the bundle, rebuilds the repository, checks connectivity and matches the refs.
  [Restore verification](restore-verification.md) has the details.
- A change in the database alone never creates that proof. A later failure adds a report. It deletes no
  snapshot and changes no earlier report.

## Health

- Health has two parts: the local verification, and the off-host state. The off-host state is complete when
  every enabled required replica holds a verified placement of every artifact, degraded when one is missing,
  and "no required target" when none is configured.
- A snapshot is healthy only when the local verification passed and the off-host state is complete. A failed
  replica never changes the local result, and an optional or disabled replica never degrades a snapshot.
- Planned: a policy without an off-host requirement and the age of a placement take part in this result. Today
  a snapshot without a required replica target is not healthy, whatever its policy says.

## Deletion

- Only the [retention workflow](retention-deletion.md) removes bytes, and only with its evidence. It then sets
  the snapshot to `deleted`. The snapshot, manifest, artifact, verification, restore, pin and deletion rows
  stay and can be queried. A change of metadata alone never claims that bytes were deleted.
- Bytes stay while another retained snapshot uses the same digest or the same replica object. The deleted
  snapshot then records `shared_reference_retained`, not an absence.

Tests: `services/vault/tests/snapshot_lifecycle.rs`, `services/vault/tests/replication.rs`,
`crates/core/tests/snapshot_manifest.rs`, `crates/persistence/tests/snapshots.rs`,
`crates/blobstore/tests/local_store.rs`.
