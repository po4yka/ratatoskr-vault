# Retention and deletion

How Vault decides which snapshots may go, and how it deletes their bytes with a waiting time and a full record.
The [worker](worker.md) applies the rules to the snapshots of each target once a day, and when the next snapshot becomes
old enough or the next grace ends. It never deletes a mirror: no part of the binary runs the plans of a target that left
the policy, which are described below and exist as a library with tests.

## Which snapshots stay

The first rule that applies decides:

| Rule | Reason in the record |
| --- | --- |
| The snapshot has an active pin | `protected_pinned` |
| It is younger than the minimum age | `protected_age_floor` |
| It is one of the newest restorable snapshots of its mirror | `protected_keep_last_restorable` |
| Its last check is missing or failed, so a person must look at it | `protected_unverified` |
| It is the newest snapshot that passed its check | `protected_newest` |
| It is the newest one that an enabled replica target holds completely | `protected_last_copy` |
| None of these | `eligible_ordinary` |

- The defaults are 2 restorable snapshots for each mirror, a minimum age of 1 day and a grace of 7 days. The
  [configuration](configuration.md) changes them.
- A snapshot is restorable when its last check and its last restore drill passed. Drills run on the newest snapshot, by
  the example configuration once a week, so the 2 kept ones of a repository that changes daily reach back 2 weeks.
- Only restorable snapshots fill the kept places, so newer failed attempts never push out the last restorable
  one. At least one is always kept.
- The same snapshots, policy, pins, target state and evaluation time give the same decision in any input order.
  In each mirror the eligible snapshots are ordered by creation time, oldest first, then by snapshot id.

## Pins

- A pin comes from an `operator`, from a `user`, or from Vault itself with the source `replaced_history`. One active pin
  of any source is enough. Nothing sets a pin of a `user` yet.
- Vault pins the last snapshot before the source [replaced its whole history](notifications.md), at most one for a target.
- An operator lists, sets and releases pins with the [commands of the binary](service-runtime.md).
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
- The clock of the database decides, never a time that the caller gives. The caller gives none: `not_before` is the time
  of the plan plus the grace of the policy that the evaluation used, or the deadline of the tombstone when that is later.
- Each pass applies the rules again. When they protect a planned snapshot, for example because a newer one failed its
  check, was pinned or lost its copy, the plan becomes `cancelled`, with the reason in the audit. A later plan starts
  a new grace.
- A longer minimum age therefore calls off every plan that has not started. That is the way to halt all deletions.

## A target without a policy

- When the governing policy of an unpinned target becomes `none`, Vault excludes the target and stores one
  tombstone in the same transaction. The tombstone holds the policy revision, the reason `policy_inactive`, the
  time and the deadline, always 30 days later. A repeated convergence uses the same tombstone. No byte is deleted.
- A new active policy before the first deletion stage returns the target to `requested`. The tombstone and its
  automatic plans become cancelled and stay as evidence. After the first stage, reactivation is refused.

## Order of a deletion

1. The local bytes of every artifact of the snapshot.
2. The bare mirror, only for a plan with a tombstone. The target is `deleting` during the plan.
3. The replica objects, one placement after another.
4. The plan becomes `completed` and the snapshot `deleted`. When the last plan of a tombstone completes, the
   target becomes `deleted`.

- The snapshot is `expired` from the first stage on. No check, drill or copy uses it any more.
- A plan moves through `planned`, `local_deleting`, `replica_deleting` and `completed`, or from `planned` to
  `cancelled`.
- A stage succeeds only after Vault verified that the bytes are absent. An object that is already absent
  counts as deleted.
- Vault checks the digest before it deletes local bytes. It refuses a mirror path that leaves the mirror root,
  and a mirror that contains a symlink or a special file.
- A failed stage has the class `local_io`, `remote_verification` or `replica_unavailable`. The plan stays
  incomplete, and a retry goes on without a second effect on finished objects. Once the replica stage has
  begun, the local stage does not run again.
- Each stage holds a lease of 1 second to 24 hours: 10 minutes, and for a replica object also the request
  timeout of its target, because Vault reads the object before and after the deletion. An expired one is
  recorded as `abandoned` and can be claimed again.

- A plan that waits only for a replica target that is no longer configured stays in `replica_deleting`. Its local bytes
  are gone and no longer count. It goes on when the target is configured again.

## Shared bytes

- A manifest stays while its mirror has any other snapshot, on this host and on the replicas, and its stage ends as
  `shared_reference_retained`. Every later manifest names the one before it, and a check follows them all.

- Before each delete Vault looks for another snapshot, not yet deleted, with the same local digest or the same
  replica object. If there is one, the bytes stay, and the stage ends as `shared_reference_retained`.
- The check and the claim hold a lock on the object, so a new snapshot or upload cannot use the bytes in
  between.

## Quota pressure

- Quota pressure can use only eligible snapshots whose grace has ended. It takes snapshots of active targets
  first, then those of excluded targets, both oldest first, until the requested bytes are reached.
- If that is not enough, the decision is `allocation_refused`. Pressure never overrides a pin, the minimum age,
  the kept snapshots, a shared reference or the grace.

## Space

Every snapshot is a full bundle, as large as its mirror. A repository takes this many of them at most, with a drill each
week (calculated, not measured):

| Changes | 2 kept (default) | 3 kept | 2 kept, but age and grace 30 days |
| --- | --- | --- | --- |
| Hourly, with the cadence `eager` | 194 | 195 | 1440 |
| Daily | 10 | 11 | 60 |
| Weekly | 3 | 4 | 9 |
| Every 20 days | 3 | 4 | 4 |
| Never | 1 | 1 | 1 |

- The rule of thumb is the number of kept ones plus 1, times the size of all mirrors, because most repositories change
  from time to time: 180 GiB for 60 GiB of mirrors. The rest of the budget is for those that change daily.
- When only the same 5 % change daily, 60 GiB of mirrors need 87 GiB.
- When less than the rule of thumb is configured, the worker says so at its start and runs.
- When the budget of the snapshots is full, new snapshots fail with `vault.storage.quota_exceeded`. The kept ones stay.

## Audit

- A pass that plans nothing stores no evaluation, because these rows are never deleted.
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
`services/vault/tests/retention.rs`, `services/vault/tests/worker_retention.rs`.
