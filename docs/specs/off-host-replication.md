# Off-host replication

How Vault copies snapshot artifacts to S3-compatible storage and proves that the copy is intact. The
[worker](worker.md) says when. [Configuration](configuration.md) lists the settings of a replica target.

## Upload and verification

- An artifact is a bundle, a manifest or an LFS object. The object key is the key prefix of the target plus
  `sha256/<2 hex>/<64 hex>`, so it depends only on the content.
- Vault first reads the remote object. If it already holds the right bytes, there is no upload. An existing
  object is never overwritten.
- An upload streams in parts of 8 MiB. Vault then downloads the object again and compares the SHA-256 and the
  length. Only this comparison creates a verified placement. A provider response, an ETag or a metadata check
  is never enough.
- The request timeout covers the whole unit: check, upload and second download. A request is retried at most
  twice.

## Work selection

- An artifact is due for an enabled target when it has no placement, or when the last verification is older
  than the cutoff that the caller gives. Missing placements come first, then the oldest verification.
- One pass admits work only inside the item, byte and concurrency limits. The rest is reported as deferred. It
  stays due, because it is read from the database again, and it is neither queued without a limit nor counted
  as complete.
- At the start Vault stores which targets the configuration names. A target that is no longer named or is disabled gets
  no work and counts for no health. Its placements stay.
- An artifact of an expired or deleted snapshot is not due.
- An artifact whose deletion plan has started is not due and cannot be claimed. Planned: the same check when a
  running upload finishes. Today an upload that began before the deletion can still record its placement.

## Attempts and placements

- One artifact and target have at most one running attempt, with a lease. An expired attempt becomes
  `abandoned` with the class `lease_expired`, and a new attempt can start.
- Each end of an attempt is stored once and never rewritten. A new verification adds an attempt and moves the
  last-verified time of the placement forward.
- The inventory holds the target name, the endpoint origin, the bucket, the prefix and the placements. A
  credential never reaches the database, a log or a metric, and provider error text is not kept.

| Failure class | Reason |
| --- | --- |
| `invalid_input`, `size_limit` | The reference, the target or the size is not allowed |
| `local_io`, `local_unavailable`, `local_digest_mismatch` | The local bytes cannot be read or are wrong |
| `remote`, `timeout` | The endpoint refuses, fails or does not answer in time |
| `remote_absent` | The object does not exist after the upload |
| `remote_checksum_mismatch`, `remote_truncated`, `remote_oversized` | The remote bytes differ |

## Outage and shutdown

- A replica failure changes only the off-host state. Vault never deletes, rewrites or stops local snapshots
  because a replica is unavailable. Replication does not share its permits with local work.
- At a shutdown the worker takes no new unit, aborts a multipart upload, and waits for a finite time. After
  that it stops the transfer. The attempt stays `running` until its lease ends, and is then recovered.

## Deletion of a replica object

- The [retention workflow](retention-deletion.md) deletes a replica object after the local stage. Vault checks
  the target, key, digest and size of the placement first.
- After the delete request Vault reads the object up to 3 times. Only a proven absence completes the stage. An
  object that is still readable is a failure, and the plan stays incomplete.
- Each placement gets its own outcome. Earlier placements and attempts stay queryable.

## Metrics

`vault_replication_attempts_total`, `vault_replication_duration_seconds` and `vault_replication_bytes_total`
carry only the target id, a closed outcome and a closed failure class, never an endpoint or a credential. The
gauges `vault_replication_backlog_items`, `vault_replication_backlog_bytes` and
`vault_replica_last_verification_age_seconds` are defined, but nothing sets them yet.

Tests: `services/vault/tests/replication.rs`, `crates/persistence/tests/replication.rs`,
`crates/blobstore/tests/s3_replica.rs`.
