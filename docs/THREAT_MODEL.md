# Vault threat model

## Assets

Private repository content, credentials, host filesystem/network, Git process integrity, snapshot/off-host integrity, retention policy, and restore evidence.

## Threats and controls

- **Malicious hooks/filters/config/helpers:** sanitized environment/config, disabled hooks/filters, no arbitrary helper execution.
- **Path traversal/symlink/device abuse:** canonical validated roots, no source-derived filesystem names, safe archive handling.
- **Resource bomb:** disk/object/ref/file/process/time/network quotas and backpressure.
- **Command injection:** no shell; fixed executable and validated args.
- **Credential exfiltration:** scoped non-interactive credentials, isolated process, redacted output, restricted egress where feasible.
- **GitHub token:** optional, one fine-grained token with only `Contents: read`. Git gets it through the
  helper and only after GitHub asked for a login, so a public repository never sees it. It is not on
  the bus and not in the database.
- **Source from a message:** a policy carries an owner and a name and never a URL. Vault builds the
  address itself, and Git gets it after `--`.
- **Personal data:** `target_users` holds user ids, which only decide who sees a mirror. They are in no
  log, metric, recorded event or append-only row, and a policy without a user removes the id. A
  notification needs its recipient: `raised_alarms` holds the id while a problem lasts, and the outbox
  until a week after the publication. Vault does not
  consume the account erasure yet; that contract stays unwired until several users exist.
- **Another repository under an old name:** Vault takes the new refs, pins the last snapshot before
  and tells the users. It cannot tell this case from a forced push that replaced every commit. One pin
  for each target, so that a hostile source cannot fill the disk.
- **Corrupt/tampered backup:** cryptographic hashes, Git verification, immutable replicas, manifest comparison, restore drills.
- **Off-host credential/endpoint abuse:** credentials exist only in environment-backed secret fields; endpoints reject user information/query/fragment and plaintext non-loopback HTTP; object keys derive only from immutable digests.
- **Remote outage or stalled multipart:** independent finite worker permits/deadlines, bounded durable backlog, closed failure classes, cooperative multipart abort, expiring recoverable leases, and unchanged local verification evidence.
- **Accidental/destructive deletion:** target and source-scoped snapshot pin precedence,
  deterministic keep/age floors, immutable grace deadline, database-time claim rechecks,
  local-first stage ordering, shared-reference suppression, exact-path/key absence proof, leases,
  and append-only audit.
- **Cross-user restore leak:** owner authorization and isolated destination.

Remote bucket policy, encryption, versioning, Object Lock, and lifecycle configuration remain
operator controls and require an authorized real-provider smoke test. Lifecycle may clean
incomplete multipart uploads only after the longest Vault attempt; it must not expire completed
objects before Vault retention authorizes deletion. Loopback S3 tests do not prove production
TLS/IAM, provider consistency, retention locks, or recoverability after version deletion.

Emergency halt means stop retention admission/workers and let finite claims expire; never shorten
or edit a tombstone deadline. Pre-effect reactivation cancels pending automatic plans. Once exact
bytes are verified absent, metadata rollback cannot restore them: recovery must use another
retained/shared snapshot or independently verified replica and append new evidence.

Re-review for new collectors, arbitrary submodule recursion, server-side restore download, remote executors, WORM storage, or automatic physical deletion.

## LFS and wiki collectors

LFS pointers, object paths, Git configuration, transfer adapters, and tool output are hostile.
Vault uses only the configured absolute `git-lfs` binary, closed typed operations and built-in
transfer modes; it disables filters, hooks, inherited configuration, prompts, and custom adapters.
Run-owned staging is bounded by bytes, objects, time, output, and confinement; symlinks and digest
mismatches fail closed before publication. Required LFS failure degrades the target and cannot be
rewritten into complete evidence.

Wiki discovery derives only the exact validated `.wiki.git` sibling and performs no checkout.
Absence is accepted only after parent access and a confirmed not-found result; auth, timeout, and
ambiguous transport errors remain failures. Provider API collectors are non-executable until the
owner approves one collector with a reviewed credential/completeness/quota/restore threat model.
