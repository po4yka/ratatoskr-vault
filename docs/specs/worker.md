# Worker

How Vault does the work that a policy asks for: what it does for each target, when, inside which limits, and what a
failure costs. [Desired state ingestion](desired-state-ingestion.md) stores the work, and this page says what happens
to it.

## When it runs

- The worker needs the settings `DATABASE`, `MIRROR`, `SNAPSHOTS` and `VERIFICATION`. Without one of them the process
  starts, logs a warning and mirrors nothing.
- It does not need the bus. Its readiness component is `worker`: `database_unavailable` while it cannot read its work.
- All planned work is in `git_vault.target_work`, one row for each target and task, and nothing is planned in memory.
  The worker looks for due work every 5 seconds and whenever a job ends.

## Tasks

| Task | Does | Next run |
| --- | --- | --- |
| `mirror` | Clones or fetches, builds a snapshot when something changed, checks it | After the cadence of the policy: `eager` 1 hour, `daily`, `weekly` |
| `verify` | Checks the snapshots whose last check failed, is missing or is older than the check interval, at most the sample size at once | When the next check becomes too old |
| `copy` | Copies what a replica target misses, and reads back what was not read for one drill interval | After 24 hours, or at once after a new snapshot |
| `drill` | Restores the newest checked snapshot into an empty directory | After the drill interval |
| `retention` | Plans the deletion of old snapshots, and deletes those whose grace has ended, by the [retention rules](retention-deletion.md) | After 24 hours, or when the next snapshot is old enough or the next grace ends |

- Every task but `mirror` waits for the first snapshot.
- A fetch that changed no ref builds no snapshot, when the latest snapshot passed its check.
- Every configured and enabled S3 target gets every snapshot. The configuration asks for the copies, not the policy:
  without a target nothing is copied, and nothing fails for that reason.
- A drill reads from a replica when one holds the whole snapshot, and from the local blobs otherwise. It works after the
  source, the mirror and the local blobs are lost.
- A policy with `include_wiki` makes the wiki a target of its own after the first good fetch of the repository.

## Where the repository is

- Vault builds `https://github.com/<owner>/<name>.git` from the policy. Without an owner and a name the target is
  `degraded` with `vault.source.unknown`, and Git does not run.
- The same repository with another name is a rename. The mirror stays, its remote changes, and it is fetched at once.
- Git asks without a credential first. Only when GitHub asks for a login does Vault try again with
  `RATATOSKR__GIT__GITHUB_TOKEN`, and it remembers for the target that a login is needed.
- Without a token such a repository is `degraded` with `vault.auth.required`. A repository that Vault read without a
  login before is `degraded` with `vault.repository.unavailable` instead: it is gone or became private.
- A source that is gone keeps its mirror and its snapshots, and its checks, copies and drills go on.
- A repository that the policy no longer names is `excluded`: no task runs for it, and nothing is deleted.
- When every commit of a repository was replaced, Vault takes the new refs and builds a new snapshot. It keeps the last
  snapshot before and [tells the users](notifications.md).

## Health

A target is `healthy` when the latest snapshot passed its last check, the last drill passed, each required replica target
holds the latest snapshot, and no task has a failure. It is `verifying` while a proof is still to come, and `degraded`
with the class of the failure otherwise. A class that means damaged bytes is named first. Vault decides this in the
transaction that ends a task.

## Limits

- At most `RATATOSKR__MIRROR__MAX_CONCURRENT_OPERATIONS` jobs run together, of all tasks, and at most one for a target.
  At most `RATATOSKR__VERIFICATION__MAX_CONCURRENT` of them are drills, and at most one is a copy: a slow line takes no
  more than one job, and the bytes of one target do not share it with those of another.
- The other tasks of a target wait while its copy runs, which can take the
  [request timeout](off-host-replication.md) for each artifact.
- A clone reserves four times the size that the policy names and a fetch twice the size of the mirror, at least 256 MiB
  and at most the per-mirror limit. Without a known size, and after a failure, it reserves the per-mirror limit. When
  less is left in the global budget, it reserves what is left. A run that outgrows a smaller reservation starts once more
  with all the room that it may have. A repository above the per-mirror limit, and a snapshot above
  `RATATOSKR__SNAPSHOTS__MAX_BUNDLE_BYTES`, fail with `vault.repository.too_large`.
- A job waits 5 minutes when running jobs hold the room that it needs. When stored data holds it, the target is
  `degraded` with `vault.storage.quota_exceeded`, and the other targets go on.
- A snapshot counts as large as its mirror against `RATATOSKR__SNAPSHOTS__GLOBAL_MAX_BYTES`, and a drill as large as the
  snapshot against the scratch budget, twice that from a replica.
- A clone, a fetch and a new snapshot also look at the free space of the disk, before they start. Less
  `RATATOSKR__MIRROR__MIN_FREE_BYTES` it must hold the reservation of the run, which becomes smaller down to 256 MiB
  first, or twice the size of the mirror for a snapshot, because a new bundle is on the disk twice until it is published.
  Otherwise the target is `degraded` with `vault.storage.disk_full`. When only running jobs are in the way, the job
  waits 5 minutes.

## Failures

- [Notifications](notifications.md) says which failures the users hear of.
- A deletion that fails on this host has the class `vault.dependency.unavailable`, and one that fails at a replica
  target `vault.remote.unavailable`. The next run goes on where it stopped.
- A failure is stored with its class, the number of failures in a row and the time of the first one. It delays only its
  own target and task.
- A transient class retries after 1 minute, then twice as long each time, up to 6 hours. Every other class needs a
  person and retries after 24 hours, or at the next start of the process, because that is when a new configuration takes
  effect.
- After `vault.remote.rate_limited` no clone and no fetch starts for 15 minutes, because the limit is that of the host
  address and not of one repository.

## Restart

- A job holds a lease of 2 minutes and renews it every 30 seconds. A job that loses its lease stops.
- A clean stop cancels the jobs and returns their work, which is due again at once and counts no failure. A copy has up
  to 10 seconds to abort its uploads.
- Work of a process that died comes back when its lease ends. It counts as a failure with
  `vault.operation.interrupted`, so that work which kills the process does not kill it in a loop.
- Before the first job, and after every lease of another process has ended, the worker removes the directories and
  temporary files that a dead process left.

Tests: `services/vault/tests/worker.rs`, `services/vault/tests/worker_retention.rs`, `crates/persistence/tests/work.rs`, `crates/core/tests/health.rs`.
