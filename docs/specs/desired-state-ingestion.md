# Desired state ingestion

How a delivered backup policy revision becomes the durable state of a target. The newest authorized revision
always governs, and every revision stays as evidence. [Target state machine](target-state-machine.md) lists
the statuses.

## Deliveries

- A delivery needs a known preservation level, a positive policy revision, a repository identity, and a
  correlation id of 1 to 256 characters. Without one of them the whole delivery is refused and no row is
  written.
- The levels are `none`, `metadata_only`, `git_mirror`, `git_mirror_with_lfs` and `complete_archive`.
- The source and the message id together identify a delivery. A replay is reported as already applied and
  changes no revision or target row. The cycle still converges the target, because the first attempt may have
  stopped before that.

## Revisions

- A revision row holds the policy revision and the correlation id. It is append-only, and a target has one row
  for each policy revision.
- Only the highest revision governs, whatever the order of arrival. An older revision that arrives late is
  stored, but it changes no status and produces no event.

## Users

- A delivery names the users in whose catalog the repository is. They are current state in `target_users`: the governing
  revision replaces them, and a user that it does not name is removed. The revision rows, the events and the logs
  hold no user id.
- Without a user the target is visible to nobody. Its mirror stays.

## Convergence

| Governing level | Target | Result |
| --- | --- | --- |
| Not `none` | Unknown repository | A new target in `requested` |
| `none` | Not pinned | `excluded`, with one active tombstone |
| `none` | Pinned | No change. The cycle reports the held-back exclusion as a divergence, and there is no tombstone |
| Not `none` | `excluded`, deletion not started | `requested`. The tombstone and the pending automatic deletion plans are cancelled |

- A first delivery with `none` also creates the target, and the same cycle excludes it.
- The status, the tombstone and the governing revision commit together. The tombstone holds the revision and
  the grace deadline, 30 days later.
- A target can be withdrawn while the worker acts on it. The job then ends without a failure, and its result does not
  move the target.
- Convergence never deletes snapshot bytes. A cancelled plan stays as audit evidence.
- After a deletion stage has started, reactivation is refused.
- A second pass over the same governing revision changes nothing, adds no revision and emits no event.
- `include_releases` and `include_issues` are reported as divergences, because no collector supports them.
- The cycle stores the work for the [worker](worker.md) and never waits for Git. A revision makes the work due at once
  when it changed the level, the wiki flag, the owner, the name or the cadence. Any other revision leaves the times
  alone.

Tests: `crates/persistence/tests/ingest.rs`, `crates/persistence/tests/transitions.rs`,
`services/vault/tests/reconcile.rs`.
