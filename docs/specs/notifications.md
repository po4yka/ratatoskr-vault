# Notifications

When Vault tells a user that something is wrong with the backups. It publishes `evt.platform.notification.raised.v1`
with the class `backup_outcome` through the outbox, one event for each user. A user hears only of the repositories in the
own catalog, and a target without a user tells nobody.

## Failures

- One notification goes out when a subject begins to fail, and none until the subject is over. The outbox row commits in
  the transaction that ends the task.
- A class that needs a person, damaged data and a full disk are news at once. Every other class that can pass by itself is
  news after the third failure in a row.
- A cause that stops many repositories is one subject for all of them: GitHub does not answer or limits the rate, GitHub
  asks for a login, the S3 storage fails, the disk is full, a storage budget is spent, the policy has no address, a
  collector is missing, or Vault itself fails. It is over when no task of a repository of the user has it any more.
- Everything else is about one repository, for example one that is gone, damaged or larger than the limit for one
  repository. The first 5 repositories with the same class are told by name. One notification stands for all others.
- A repository that was told stays one subject until the failing task succeeds, whatever its later failures are.
- When 50 repositories do not fit into the budget, the user gets one notification.

## A replaced history

- Vault keeps the first commits, those without a parent, of all refs that the source had. Two histories with a common
  commit have a common first commit. When a fetch brings none of the known ones, the source replaced its whole history: by
  a forced push, or because it is another repository under the same name. Vault cannot tell which, and takes the new refs.
- Before the new snapshot, and in one transaction, Vault pins the last snapshot and tells the users. The notification
  names the snapshot and the [command](service-runtime.md) that releases the pin.
- A target has at most one such pin. The next replacement adds none, because the first one keeps the most, and a hostile
  source must not fill the disk. The users then hear of it again after 30 days at the earliest.
- After the release the next replacement pins and tells again.
- A rewritten branch, or a new branch with a first commit of its own, is no replacement while any ref of the source still
  leads to a known first commit.
- Known limit: GitHub also shows the commits of old pull requests as refs. A forced push in a repository with pull
  requests is therefore no replacement for Vault, but another repository under the same name is one.
- A comparison that fails is logged, and the snapshot is built anyway. That is the case above 100,000 first commits.

## Contents and personal data

- A text comes from a fixed list, with at most the owner and name of the repository and the ids of a snapshot and a pin.
  It never holds an address, a path, a failure code or a text of Git, GitHub or S3.
- `raised_alarms` holds the user id and the subject while the subject lasts. A user who leaves the policy loses the rows
  within a minute. The outbox row, which holds the user id too, goes a week after it was published.

Tests: `crates/core/tests/alarm.rs`, `crates/persistence/tests/alarms.rs`, `services/vault/tests/worker.rs`.
