# Retention and deletion

How Vault decides which snapshots may go, and how it deletes their bytes with a waiting time and a full record.
The workflow exists as a library with tests, and the binary does not schedule it yet.

## Which snapshots stay

The first rule that applies decides:

| Rule | Reason in the record |
| --- | --- |
| The snapshot has an active pin | `protected_pinned` |
| It is younger than the minimum age | `protected_age_floor` |
| It is one of the newest restorable snapshots of its mirror | `protected_keep_last_restorable` |
| None of these | `eligible_ordinary` |

- The defaults are 3 restorable snapshots for each mirror, a minimum age of 30 days and a grace of 30 days.
- Only restorable snapshots fill the kept places, so newer failed attempts never push out the last restorable
  one. At least one is always kept.
- The same snapshots, policy, pins, target state and evaluation time give the same decision in any input order.
  In each mirror the eligible snapshots are ordered by creation time, oldest first, then by snapshot id.

## Pins

- A pin comes from an `operator` or a `user`. One active pin of either source is enough.
- An active pin blocks an automatic deletion plan and every stage of one, also under quota pressure and for a
  target that left the policy. The refusal is recorded as `protected_pinned`.
- A pin ends only by an explicit, recorded unpin. The history stays queryable. A later evaluation can then
  select the snapshot, under the normal policy and grace.
- Planned: the same protection against a plan that an operator requests. Today Vault checks pins only for
  automatic plans.

## Grace

- Every deletion starts with a stored plan that has a fixed `not_before` time. No stage runs before it: neither
  the schedule, nor quota pressure, an operator or a retry can shorten it.
- An early attempt deletes nothing and adds a `grace_active` refusal to the audit. The database refuses it too.
- The clock of the database decides, never a time that the caller gives.
- Known limit: the caller chooses `not_before` when it creates the plan. Vault checks only that it is later
  than the tombstone time of the plan. It does not compare it with the grace of the policy.

## A target without a policy

- When the governing policy of an unpinned target becomes `none`, Vault excludes the target and stores one
  tombstone in the same transaction. The tombstone holds the policy revision, the reason `policy_inactive`, the
  time and the deadline, 30 days later. A repeated convergence uses the same tombstone. No byte is deleted.
- A new active policy before the first deletion stage returns the target to `requested`. The tombstone and its
  automatic plans become cancelled and stay as evidence. After the first stage, reactivation is refused.

## Order of a deletion

1. The local bytes of every artifact of the snapshot.
2. The bare mirror, only for a plan with a tombstone. The target is `deleting` during the plan.
3. The replica objects, one placement after another.
4. The plan becomes `completed` and the snapshot `deleted`. When the last plan of a tombstone completes, the
   target becomes `deleted`.

- A plan moves through `planned`, `local_deleting`, `replica_deleting` and `completed`, or from `planned` to
  `cancelled`.
- A stage succeeds only after Vault verified that the bytes are absent. An object that is already absent
  counts as deleted.
- Vault checks the digest before it deletes local bytes. It refuses a mirror path that leaves the mirror root,
  and a mirror that contains a symlink or a special file.
- A failed stage has the class `local_io`, `remote_verification` or `replica_unavailable`. The plan stays
  incomplete, and a retry goes on without a second effect on finished objects. Once the replica stage has
  begun, the local stage does not run again.
- Each stage holds a lease of 1 second to 24 hours. An expired one is recorded as `abandoned` and can be
  claimed again.

## Shared bytes

- Before each delete Vault looks for another snapshot, not yet deleted, with the same local digest or the same
  replica object. If there is one, the bytes stay, and the stage ends as `shared_reference_retained`.
- The check and the claim hold a lock on the object, so a new snapshot or upload cannot use the bytes in
  between.

## Quota pressure

- Quota pressure can use only eligible snapshots whose grace has ended. It takes snapshots of active targets
  first, then those of excluded targets, both oldest first, until the requested bytes are reached.
- If that is not enough, the decision is `allocation_refused`. Pressure never overrides a pin, the minimum age,
  the kept snapshots, a shared reference or the grace.

## Audit

- An evaluation stores the policy values, the time, the mode (`scheduled` or `quota_pressure`), the outcome,
  the correlation id, and each candidate in order with its reason, pins, size and deadline.
  Besides the reasons above, a candidate can be `eligible_inactive_target` or `grace_active`.
- The audit is append-only and also records pins, unpins, tombstones, plans, stages and refusals.
- A stage attempt keeps its artifact, replica placement, times, outcome and failure class.
- Queries by target or by snapshot return rows by time and then id, 1 to 1000 in a page. They work after the
  bytes are gone.
- `vault_retention_decisions_total`, `vault_retention_refusals_total`, `vault_retention_stage_attempts_total`
  and `vault_retention_stage_duration_seconds` have closed labels only, never a target, snapshot, digest or
  object key.

Tests: `crates/core/tests/retention.rs`, `crates/persistence/tests/retention.rs`,
`services/vault/tests/retention.rs`.
