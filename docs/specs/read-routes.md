# Read routes

What a user can read from Vault: the own mirrors with their state, their snapshots and restore drills, and an overview. Platform's Edge proxies the
prefix `/v1/vault` unchanged to the listener `RATATOSKR__API__BIND`, default `127.0.0.1:8093`.

## Caller

- Edge authenticates the user and names them in the header `x-ratatoskr-user-id`, a UUID. A missing, repeated or malformed
  header is `401`.
- The listener is loopback only and trusts the header. Edge removes any `x-ratatoskr-` header that a client sends.
- A user sees a repository only while the current policy names the user for it, and a wiki when they see its repository.
  A mirror of another user, one of nobody and one that does not exist give the same `404`.

## Routes

| Route | Answer | Example |
| --- | --- | --- |
| `GET /v1/vault/mirrors` | A list of mirrors, newest `added_at` first | [mirrors.json](../examples/read-routes/mirrors.json) |
| `GET /v1/vault/mirrors/{mirror_id}` | One mirror | [mirror.json](../examples/read-routes/mirror.json) |
| `GET /v1/vault/mirrors/{mirror_id}/snapshots` | A list of the kept snapshots of one mirror, newest `created_at` first | [snapshots.json](../examples/read-routes/snapshots.json) |
| `GET /v1/vault/drills` | A list of restore drills, newest `finished_at` first | [drills.json](../examples/read-routes/drills.json) |
| `GET /v1/vault/overview` | The mirrors of the user by state, and the space of Vault | [overview.json](../examples/read-routes/overview.json) |

- Nothing else answers on the listener. Another path is `404` and another method on a route is `405`. No route changes
  anything: a pin, for example, is a [command of the operator](service-runtime.md).
- Every answer has `Cache-Control: no-store`.
- A time is a contract `WireTimestamp`: RFC 3339 in UTC with `Z`. A value that Vault does not have is `null`, and the
  member is always there.
- Each example is the answer of the real handler to synthetic rows. A test fails when a file and the handler differ.

## Lists

- A list is `{"items": [...], "next_cursor": "..."}`. `next_cursor` is `null` on the last page.
- `limit` is 1 to 100, default 25. `cursor` is opaque and belongs to the list that returned it.
- The cursor names the time and the id of the last row. Neither ever changes, so a full walk visits each row once, also
  while the worker writes. A row that arrives during a walk appears only if its place is still ahead.
- An unknown or repeated parameter, a value outside its rule and a cursor that does not decode are `400`. The routes
  for one mirror and for the overview take no parameter.
- A page is one query, whatever its size. The list of snapshots adds one that checks the mirror.

## A mirror

| Member | Meaning |
| --- | --- |
| `mirror_id` | The identity in Vault. It stays when the repository gets another name |
| `kind`, `parent_mirror_id` | `repository`, or `wiki` with the mirror of its repository |
| `repository_id` | The id in the GitHub catalog, `/v1/gh/repositories/{id}`. A wiki has the id of its repository |
| `full_name` | `owner/name` of the repository in the last policy, or `null` when no policy named it |
| `state` | The [state](target-state-machine.md) of the target. Only `healthy` means that the policy is met |
| `failure_code` | Why the state is `degraded`: a closed `vault.` code |
| `policy` | What the user wants: `level`, `cadence`, `pinned` and the three `include_` flags of the policy contract |
| `added_at` | When Vault first heard of the repository |
| `size_bytes` | The space of the mirror on the host, without its snapshots |
| `last_fetch_at` | The end of the last fetch that succeeded |
| `last_snapshot` | The newest kept snapshot, checked or not. The `size_bytes` of a snapshot counts the LFS objects and not the manifest |
| `last_check` | The newest check of a snapshot, passed or failed. The snapshot can be deleted since |
| `last_verified_snapshot` | The newest kept snapshot whose last check passed, with the time of that check |
| `last_copy` | The newest kept snapshot whose objects are all in one enabled S3 storage. `verified_at` is the oldest time at which one of them was last read back and compared |
| `last_drill` | The newest restore drill, passed or failed. The snapshot can be deleted since |

- A successful fetch is not a backup. A client shows `last_verified_snapshot` as the age of the backup, not
  `last_fetch_at`.
- A repository that left the policy stays in the list with the level `none` when the policy still names the user. A
  mirror whose policy names nobody is visible to nobody, although Vault keeps it.

## A snapshot

- The list has the snapshots whose bytes Vault keeps, not the failed, quarantined, expired and deleted ones. `state` is the
  state of the [schema](git-vault-schema.md).
- `last_check`, `last_copy` and `last_drill` are about this snapshot and `null` when there was none.
- `pins` names what protects the snapshot from [deletion](retention-deletion.md) now: `operator`, `user` or
  `replaced_history`, since when, and the id that the command of the operator takes. The reason that an operator wrote is
  not shown, because it can hold anything.

## A drill

`source` says which bytes the drill restored: `local`, or `replica` for the S3 storage. The `failure_code` of a drill and of
a check is `null` or one of `hash_mismatch`, `manifest_invalid`, `bundle_invalid`, `isolation_failed`, `ref_mismatch`,
`replica_unavailable`, `lfs_invalid`, `timed_out` and `disk_full`. `lfs_restored` is `null` when the snapshot has no LFS
objects. A drill stays in the list after its snapshot was deleted.

## The overview

- `states` counts the mirrors of the user, wikis included, in each state. Every state is there, also with 0. `mirrors` is
  the sum.
- `space` is about all users together, because they share the budgets. `used_bytes` counts equal bytes of snapshots once
  and leaves out reservations of running work. `budget_bytes` is `null` when that part is not configured.

## Refusals

Every refusal is a contract error envelope with a fixed sentence.

| Status | Code |
| --- | --- |
| `400` | `vault.request.invalid` |
| `401` | `vault.request.unauthenticated` |
| `404` | `vault.mirror.not_found`, `vault.route.not_found` |
| `405` | `vault.request.method_not_allowed` |
| `503` | `vault.archive.unavailable`, retryable |

No answer holds a credential, a local path, an address or a bucket of the storage, a digest, a user id, or an error text of
Git, GitHub, S3 or the database.

Tests: `services/vault/tests/read_routes.rs`. `VAULT_UPDATE_EXAMPLES=1` writes the examples again.
