# Target state machine

The statuses of a backup target and the moves between them. The application and the database hold the same
map, so a manual `UPDATE` meets the same rule as Vault.

## Legal moves

| From | To |
| --- | --- |
| `requested` | `cloning`, `fetching`, `degraded`, `excluded` |
| `cloning` | `ready`, `degraded`, `excluded` |
| `ready` | `fetching`, `snapshotting`, `degraded`, `paused`, `excluded` |
| `fetching` | `snapshotting`, `ready`, `degraded`, `paused`, `excluded` |
| `snapshotting` | `verifying`, `degraded`, `excluded` |
| `verifying` | `healthy`, `fetching`, `degraded`, `excluded` |
| `healthy` | `fetching`, `verifying`, `degraded`, `paused`, `excluded` |
| `degraded` | `fetching`, `cloning`, `verifying`, `paused`, `excluded` |
| `paused` | `ready`, `excluded` |
| `excluded` | `requested`, `deleting` |
| `deleting` | `deleted` |
| `deleted` | none |

- Any other status value or move is refused, and the stored status stays.
- `excluded` to `deleting` also needs an unpinned target, an active tombstone whose grace has ended, and an
  open deletion plan without an active pin on its snapshot.
- `deleting` to `deleted` also needs completion evidence for every required deletion stage.
- `excluded` to `requested` is possible only before the deletion begins.

| SQLSTATE | Refusal |
| --- | --- |
| `VLT01` | A move outside the map |
| `VLT05` | `deleting` without an executable, unpinned tombstone |
| `VLT06` | `deleted` without completed plans |

## Events

- Every move, whoever makes it, commits the new status together with exactly one `vault.target.state_changed.v1` in
  `git_vault.events`. The event names the target, the previous and the new status, the governing policy
  revision, the correlation id and, for `degraded`, the class of the failure. The first enrolment has no previous status. If the transaction fails, neither the status
  nor the event remains.
- A write of the current status is an annotation. It succeeds and produces no event.

## Agreement

A test compares the two maps for every ordered pair of statuses against a disposable database.

Tests: `crates/persistence/tests/agreement.rs`, `crates/persistence/tests/transitions.rs`,
`crates/persistence/tests/retention.rs`.
