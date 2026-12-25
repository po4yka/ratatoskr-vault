# Configuration

The settings of the `ratatoskr-vault` process and the rules that stop a wrong deployment at startup. The
operator sets them as environment variables.

## Source and strictness

- The environment is the only source. A name starts with `RATATOSKR__`, and `__` separates the levels:
  `RATATOSKR__ADMIN__BIND` is `admin.bind`. There is no configuration file.
- A variable with the prefix that names no setting stops the load, and so does a value of the wrong type. The
  error names the key. This step stops at the first problem.
- Validation then checks all rules and reports every violation at once: the key, the environment variable and
  the rule, never the supplied value.
- A secret has no `Display`, and `Debug` shows it redacted. No report and no debug output contains it.

## Process

Every name in the tables starts with `RATATOSKR__`.

| Setting | Default | Rule |
| --- | --- | --- |
| `ADMIN__BIND` | `127.0.0.1:9570` | A socket address |
| `API__BIND` | `127.0.0.1:8093` | A loopback address other than `ADMIN__BIND`. Used only with a database |
| `DATABASE__URL` | none | Secret, `postgres://` or `postgresql://`. Optional |
| `DATABASE__MAX_CONNECTIONS` | 10 | 1 to 100 |
| `DATABASE__ACQUIRE_TIMEOUT_SECONDS` | 5 | 1 to 30 |
| `SHUTDOWN__DRAIN_SECONDS` | 5 | 0 to 60 |
| `SHUTDOWN__GRACE_SECONDS` | 25 | 1 to 120. Drain plus grace is at most 120 |
| `TELEMETRY__LOG_FORMAT` | `json` | `json` or `pretty` |
| `TELEMETRY__LOG_FILTER` | `info` | A valid filter directive |
| `TELEMETRY__OTLP__ENDPOINT` | none | `http://` or `https://`. Optional |
| `TELEMETRY__OTLP__TIMEOUT_SECONDS` | 5 | 1 to 60 |
| `TELEMETRY__OTLP__HEADERS__<NAME>` | none | Secret. The name matches `^[a-z0-9-]{1,64}$` |

- Without a database the process still serves the admin endpoints, without the [read routes](read-routes.md), and
  readiness has no `database` check.
- Without an OTLP endpoint the process warns at startup and still creates real trace ids.

## Policy bus

- `BUS__URL` is a `nats://` or `tls://` address without credentials, path or query. It needs the database.
- `BUS__NKEY_SEED_PATH` is an absolute path. A `tls://` address requires it.

## Mirrors

Without the `MIRROR__` section there is no mirror lifecycle.

- `MIRROR__ROOT` and `MIRROR__WORK_ROOT` are absolute and different.
- `MIRROR__PER_MIRROR_MAX_BYTES` and `MIRROR__GLOBAL_MAX_BYTES` are positive.
- `MIRROR__MIN_FREE_BYTES` is the space that Vault leaves free on its disk, by default 21474836480 (20 GiB). The
  [worker](worker.md) says what it refuses. 0 switches the reserve off.
- `MIRROR__MAX_CONCURRENT_OPERATIONS` is 4, and no other value is accepted.

## Git

- `GIT__BINARY` is the absolute path of Git, by default `/usr/bin/git`. [Git execution](git-execution.md) names the
  version that it needs.
- `GIT__GITHUB_TOKEN` is an optional secret on one line: a fine-grained token with only `Contents: read`. The
  [worker](worker.md) says when it is used.

## Snapshots

The `SNAPSHOTS__` section needs the mirror section.

- `SNAPSHOTS__ROOT` is absolute. It and every other root must not be equal or contain each other.
- `SNAPSHOTS__MAX_BUNDLE_BYTES` is positive: the largest file of a snapshot.
- `SNAPSHOTS__GLOBAL_MAX_BYTES` is at least that large: the space of all snapshots.

## Retention

The [retention rules](retention-deletion.md) say what these windows do and how much space they cost.

- `RETENTION__KEEP_LAST_RESTORABLE` is 1 to 1000000, by default 2.
- `RETENTION__MINIMUM_AGE_SECONDS` is 0 to 315360000, by default 86400 (1 day).
- `RETENTION__GRACE_SECONDS` is 1 to 315360000, by default 604800 (7 days). A plan keeps the grace that it started with.

## Disk space

- Vault keeps its own budgets, and refuses new work when less than `MIRROR__MIN_FREE_BYTES` would stay free. That is the
  last line, because no backup is made then. The operator must keep the sum of
  `MIRROR__GLOBAL_MAX_BYTES`, `SNAPSHOTS__GLOBAL_MAX_BYTES` and `VERIFICATION__SCRATCH_BYTE_BUDGET` below the size of the
  disk, with room for everything else on it. No start check compares them.
- `.env.example` has 60 GiB, 200 GiB and 20 GiB, which leaves about 165 GB of a 466 GB disk. A new bundle is on the disk
  twice until it is published, at most `SNAPSHOTS__MAX_BUNDLE_BYTES` for each running job.
- Rule of thumb: `SNAPSHOTS__GLOBAL_MAX_BYTES` needs `KEEP_LAST_RESTORABLE` plus 1 times `MIRROR__GLOBAL_MAX_BYTES`,
  because every repository that changes from time to time ends at that many full bundles. With less, the worker logs one
  warning with both numbers at its start and runs. When that budget is full, new snapshots of all repositories fail.

## Git LFS

The `LFS__` section needs the mirror section.

- `LFS__BINARY` is an absolute path.
- `LFS__STAGE_MAX_BYTES` is positive and not above the per-mirror or the global byte limit.
- `LFS__MAX_OBJECTS` and `LFS__OPERATION_TIMEOUT_SECONDS` are positive.

## Verification and restore drills

The `VERIFICATION__` section needs the mirror section.

- `VERIFICATION__SCRATCH_ROOT` is absolute. Neither it and the mirror root nor it and the work root may be
  equal or contain each other.
- `VERIFICATION__VERIFICATION_FREQUENCY_SECONDS`, `VERIFICATION__DRILL_FREQUENCY_SECONDS`,
  `VERIFICATION__SAMPLE_SIZE`, `VERIFICATION__SCRATCH_BYTE_BUDGET` and
  `VERIFICATION__PER_DRILL_TIMEOUT_SECONDS` are positive.
- `VERIFICATION__MAX_CONCURRENT` is 1 to 4.
- `VERIFICATION__MANIFEST_SIGNING_SEED` is a secret of 64 lowercase hex characters. Any 32 bytes are a valid Ed25519
  seed, so `openssl rand -hex 32` makes one.
- Vault derives the public key of the seed and always trusts it.
- `VERIFICATION__TRUSTED_MANIFEST_PUBLIC_KEYS__<KEY_ID>` is optional and adds further trusted keys. The key id is a
  SHA-256 value and the entry is an Ed25519 public key in 64 lowercase hex characters. The own key may be listed too.

### The seed needs a backup outside the host

The seed signs every manifest, and Vault stores it nowhere. When it is lost:

- A manifest names only the id of its key, so the public key cannot be read back from the stored snapshots, and
  Vault cannot prove any earlier snapshot. Each check of one fails with `manifest_invalid`, also on an off-host copy.
- A new seed alone does not help. A new manifest links to the earlier ones of its mirror, so its check fails too.
- The bundles stay ordinary Git bundles. Git can still restore them by hand, without the proof that Vault wrote them.

To change the seed on purpose, first list the public key of the old one as a trusted key. It is all that the earlier
manifests need. `key.pub` holds it after these commands, which run in Bash and read the old seed
from the file `seed`:

```bash
{ printf 302e020100300506032b657004220420; cat seed; } | tr -d '\n' > key.hex
printf "$(sed 's/../\\x&/g' key.hex)" | openssl pkey -inform DER -pubout -outform DER | tail -c 32 > key.pub
sha256sum < key.pub                     # <KEY_ID>
od -An -tx1 -v < key.pub | tr -d ' \n'  # the entry
rm key.hex                              # it holds the seed
```

## Off-host replicas

Each enabled target is `REPLICAS__TARGETS__<TARGET>__` plus these names. A disabled target is not validated.

| Name | Rule |
| --- | --- |
| `ENDPOINT` | An `https` S3-compatible origin without credentials or a path. `http` only for a loopback host |
| `BUCKET`, `REGION` | Required |
| `KEY_PREFIX` | Optional, empty by default |
| `ENABLED`, `REQUIRED` | `true` by default |
| `ACCESS_KEY`, `SECRET_ACCESS_KEY` | Required secrets |
| `SESSION_TOKEN` | Optional secret |
| `CONNECT_TIMEOUT_SECONDS` | Positive, by default 5 |
| `REQUEST_TIMEOUT_SECONDS` | Positive, by default 10800 (3 hours). The whole transfer of one artifact, so 10 GiB need about 2 MB/s for the upload and the read-back together |
| `ATTEMPT_TIMEOUT_SECONDS` | Positive, by default 60. One request, which carries at most 8 MiB. It ends a dead connection |
| `MAX_OBJECT_BYTES`, `MAX_BACKLOG_ITEMS`, `MAX_BACKLOG_BYTES` | Positive. By default 21474836480 (20 GiB), 64 and 42949672960 (40 GiB) |
| `MAX_CONCURRENT` | 1 to 4, by default 2 |

The S3 client is built from these values only. Vault never reads credential files, instance metadata,
container metadata or a credential chain of the provider.

Tests: `crates/core/tests/config_strictness.rs`, `services/vault/tests/boot.rs`.
