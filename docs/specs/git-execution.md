# Git execution

How Vault runs the system Git and Git LFS binaries. No repository, URL, ref name or configuration can leave
the limits that Vault sets. Every workflow that touches Git uses this runner.

## Commands

- Typed code builds an argument vector, and Vault starts the binary directly, without a shell. Only
  the credential helper runs through a shell, which Git starts ([Credentials](#credentials)).
- The caller gives the runner a list of allowed subcommands. A subcommand outside the list is refused before a
  process starts. The runner knows `init`, `version`, `fsck`, `fetch`, `rev-list`, `clone`, `show-ref`,
  `bundle`, `ls-remote` and `remote`.
- Ref names, object ids and Git output are opaque data. They never become part of a command, a path or a
  storage key. One command reads object ids from its stdin, `rev-list` for the first commits, and only full
  hexadecimal ids get there. A ref name with shell metacharacters survives byte for byte.

## Source URLs

- A URL needs the scheme `https` or `file` and must not begin with `-`. `http://`, `ext::`, `gitserver::` and
  an option such as `--upload-pack`, `--config` or `-c` are refused before a process starts.
- Git may use exactly the transport of the source: `GIT_ALLOW_PROTOCOL` is `https` or `file`, and `file` for a
  command without a remote. A redirect cannot turn an `https` fetch into a read of a local file.

## Paths

- Each path resolves inside a Vault-owned root at the time of use. An absolute path, a `..` that leaves the
  root, and a symlink in any existing part of the path are refused, and nothing is created.
- A mirror path comes from the internal target id. A name from the provider never becomes a path segment.
- A caller can add denied roots. An operand inside one is refused before a process starts.

## Environment

- The child gets a fixed list of variables (`CHILD_ENV_KEYS`, plus fixed settings for Git LFS) and nothing
  from the process environment of Vault.
- System and global Git configuration, terminal prompts, askpass programs and pagers are disabled.
- Every call sets `core.hooksPath` to `/dev/null`. A hook of the repository never runs, whatever its own
  configuration says.

## Limits

- Every call has a wall-clock deadline and a byte cap for each output stream.
- The deadline follows the size: 10 minutes, plus one second for each MiB that the command works on. The disk,
  one CPU core and a home connection are all faster than 1 MiB per second, so only a command that hangs meets
  the deadline, and a small repository that hangs frees its place within minutes.
- Git ends a transfer that moves less than 1000 bytes per second for 2 minutes.
- `git gc` never detaches from the command that starts it, so it stays inside the limits and rewrites no pack
  while a later check reads it.
- A ref listing may write 64 MiB, which is about 600 000 refs. Objects are counted by Git and not listed.
- At the deadline the whole process group is killed and reaped, and the call reports `Timeout`.
- A stream above its cap kills the group. The error `OutputLimitExceeded` names the stream, and at most the cap
  is retained.
- A cancelled call also kills the group, with all descendants.
- A completed call reports the exit code, both streams, whether each one was truncated, and the duration.

## Credentials

- Git gets a credential only through a helper and a secret file for one operation. The helper is the service
  binary itself: Git starts `ratatoskr-vault git-credential <secret file> get`. It reads no configuration,
  answers with one `username=` line and one `password=` line and nothing else, and ignores `store` and `erase`.
  Without a file or an action it exits 1 and prints no answer.
- The service reads its own path once, at its start. A binary that is replaced under a running service is the
  helper of that service from then on, until the restart.
- Git starts the helper through `/bin/sh`. When the path of the binary or of the secret file is not absolute, or
  holds anything but ASCII letters, digits and `/._-+`, the operation is refused with `CredentialWriteFailed`
  before Git starts.
- The file has mode 0600, in a run directory that is created with mode 0700, whatever the umask of the host
  is. A run directory that already exists with wider permissions is refused with `CredentialWriteFailed`, and
  Vault does not change its mode.
- The helper is set for the scheme and host of the source only. Git does not ask it for another host after a
  redirect.
- The secret appears in no argument and no environment variable. Each occurrence in the output becomes
  `[redacted]` before the result leaves the runner.
- The file is removed after the operation.

## Integrity and errors

- A failed `fsck` is `IntegrityCheckFailed` with an excerpt of at most 512 bytes. A partial clone with missing
  promisor objects gives this error, never a success or a hang.
- A failed clone, fetch or listing has a closed class that comes from the diagnostics of Git: authentication
  required, not found, rate limited, disk full, or unavailable for everything else. The text itself is not kept.
- The other errors are `DisallowedSubcommand`, `SpawnFailed`, `InvalidSourceUrl`, `PathOutsideConfinement`,
  `Timeout`, `OutputLimitExceeded` and `CredentialWriteFailed`.

## Bundles and restore

- The typed bundle operation always takes all refs and writes to a confined path.
- Restore operations are bundle verification, a bare restore from a bundle, the listing of all refs and the
  connectivity check. Their inputs stay in the artifact root and the drill scratch root, and the live mirror
  root is a denied root.
- In a restore every network transport, hook, filter, inherited configuration and credential helper is off.

## Git LFS

- Vault starts the configured `git-lfs` binary directly for four operations: the version, a fetch of all refs,
  the list of referenced objects and the object check.
- There is no checkout, hook or filter, and mirror, staging and object paths stay in Vault-owned roots. The
  same environment, credential, deadline, output and process-group rules apply.
- A cancelled operation returns a typed interruption with redacted output.

## Words of Git

- Git has no code for the reason of a failure, so Vault reads its English messages. The child has `LANG=C.UTF-8` and no
  other locale variable, whatever the host has.
- The words change between versions. The tests ran with Git 2.39.5 of Debian 12, with Git 2.43.0 in the development
  container and with Git 2.56.1 in CI. The host needs Git 2.39.5 or later, because no older one was tried. In 2.56.1
  the messages about refs that block each other and about a rate limit are new, and Vault knows both forms.
- A message that Vault does not know counts as `vault.remote.unavailable`. It is tried again and deletes nothing.

## Wiki probe

- Vault finds a wiki with `ls-remote` on `<repository>.wiki.git`, next to a validated repository URL.
- The result is present, absent, authentication failure, timeout or another failure. Absent needs a clear
  "not found" while access to the repository itself is proven. A failure without a class, and a wiki without
  refs, never count as absence.
- The probe creates no working tree and no file outside its run root.

## Hostile fixtures

The test suite builds its hostile repositories with a deterministic generator: two builds of one fixture have
the same commit ids. A repository with blobs of several megabytes passes verification in the default limits.

Tests: `services/vault/tests/credential_helper.rs`, `crates/gitrunner/tests/allowlist.rs`,
`crates/gitrunner/tests/bounds.rs`,
`crates/gitrunner/tests/bundle.rs`, `crates/gitrunner/tests/credentials.rs`,
`crates/gitrunner/tests/hostile_repositories.rs`, `crates/gitrunner/tests/lfs.rs`,
`crates/gitrunner/tests/probe.rs`, `crates/gitrunner/tests/wiki.rs`.
