# Developing Ratatoskr Vault

> Status: Implemented (foundation through retention and staged deletion)
> Last reviewed: 2026-12-23

The service foundation exists: a Rust workspace with typed configuration, telemetry, the admin plane, and the first version of the `git_vault` schema. Desired-state reconciliation converges delivered policies into guarded target state, `crates/gitrunner` executes system Git and Git LFS binaries under structural confinement, and the local lifecycle performs initial clone and periodic fetch with four permits, finite combined byte reservations, cancellation checkpoints, and post-operation integrity evidence. Local immutable bundle snapshots, signed manifests, scheduled stored-byte verification, isolated Git/LFS restore drills, verified S3-compatible replicas, independently mirrored wiki sibling targets, deterministic retention, source-scoped pins, fixed-grace tombstones, local-first verified deletion, per-replica verified deletion, crash recovery, and append-only audit queries are implemented. Provider-API auxiliary collectors remain separately approval-gated and absent. The process runs the operator plane and the backup-policy lane; mirror execution for the enrolled targets, provider lifecycle management, legacy adoption, and publication of any outbox event other than the policy acknowledgement remain later work.

## Toolchain

Rust/Tokio on the toolchain `rust-toolchain.toml` pins (1.97.0, with rustfmt and clippy). rustup installs it on first use. The real LFS acceptance fixture additionally requires the separate `git-lfs` program; CI installs the distribution package explicitly, while macOS developers can use Homebrew's `git-lfs` package.

## Local dependencies

A PostgreSQL server is needed by every persistence test and by the boot test:

```bash
docker compose up -d
```

`compose.yaml` serves PostgreSQL 17 on 5432 with user/password/database `vault`, byte-identical to `.env.example`, the default in `crates/persistence/src/test_support.rs`, and CI. If another Ratatoskr repository's postgres occupies 5432, either stop it or point the suite elsewhere with `VAULT_TEST_DATABASE_URL`. The policy-lane tests also need a NATS server with JetStream (the `nats-server` program on `PATH`, for the tests that start their own broker, and a running server for the shared one). Start one on a free port and point the suite at it with `VAULT_TEST_NATS_URL` (default `nats://127.0.0.1:4222`):

```bash
nats-server -js -a 127.0.0.1 -p 4222 &
```

Tests that spawn a private broker choose a free loopback port; `VAULT_TEST_NATS_PORTS=<start>-<end>` confines them to a range. A missing broker fails the suite, it never skips. Snapshot tests use a temporary local filesystem BlobStore. Replica and retention-deletion tests use an in-process Axum S3-compatible request-subset harness bound to `127.0.0.1:0`; they use no personal credentials or provider account. They prove exact-key DELETE/GET absence behavior against the adapter contract, not production TLS, IAM, versioning, Object Lock, provider consistency, or lifecycle compatibility. Run a separately authorized real-provider smoke test before enabling destructive production retention.

The default retention policy is keep three restorable snapshots per mirror, a 30-day age floor,
and a 30-day immutable deletion grace. Schema bounds are documented in `README.md`. To halt a
worker, stop retention admission/process execution and allow finite leases to expire; never edit
deadlines or terminal evidence. Reactivation cancels only pre-effect plans. Bytes already verified
absent require restore/republication from retained evidence; metadata rollback alone is forbidden.

### Rust — also the CI gate

The gate is `.github/workflows/ci.yml`; this list and that job's `run:` steps are one list, and a step in ci.yml fails when they differ. Run them in this order before declaring any change done:

```bash
cargo fetch --locked
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --workspace --locked
cargo test --workspace --locked
cargo build --workspace --locked --release
```

`cargo deny check` is not in this list: it runs in its own `deny` job in ci.yml, separate from the
gate, so a new RustSec advisory cannot hide a clippy or test failure behind it. It reads RustSec
advisories, licences, duplicate versions and the source policy (`deny.toml`). Install once with
`cargo install cargo-deny` and run it locally before declaring any change done, same as the list
above.

Notes on individual steps:

- `cargo clippy` carries the size limits from `clippy.toml`: functions at most 100 code lines, signatures at most 7 arguments, blocks at most 5 deep. An exception is `#[expect(clippy::too_many_lines, reason = "...")]` at the site, never a raised number.
- The file-length limit (850 lines in a tracked `.rs` file) runs as the awk step between clippy and build in ci.yml. Run it locally with: `git ls-files -z "*.rs" | xargs -0 -r wc -l | awk '$2 != "total" && $1 > 850 { print; bad = 1 } END { exit bad }'`
- The tests need the database above; they fail loudly when it is unreachable rather than skipping.

## Running the service

```bash
export RATATOSKR__DATABASE__URL="postgres://vault:vault@127.0.0.1:5432/vault"
cargo run -p ratatoskr-vault
```

The operator listener binds `127.0.0.1:9570` by default:

- `GET /health/live` — liveness; consults nothing external;
- `GET /health/ready` — readiness with named checks (startup, drain, database when configured, bus when configured); the process is ready only when every reported check passes;
- `GET /metrics` — Prometheus text exposition;
- `GET /version` — build identity.

Validate an environment without starting anything:

```bash
ratatoskr-vault check-config   # exit 0 valid, exit 78 invalid
```

Exit codes: `0` clean run, `1` runtime startup failure (telemetry, route build, bind), `78` `EX_CONFIG`.

## Schema

One file: `schema.sql` at the repository root, applied by the binary at startup to a fresh database, embedded at compile time into `ratatoskr-vault-persistence`. There are no migrations and no migration tooling: a schema change edits `schema.sql` in place, and a test database is created from that definition (`TestDatabase::create`). While the development status holds this is binding; see README.

To reset a dirty local database: drop it (`docker compose down -v` recreates the cluster) — there is no upgrade path to preserve.

## Message bus: the policy lane (XR-021)

Set `RATATOSKR__BUS__URL` (`nats://` or `tls://`) to run the lane; it requires `RATATOSKR__DATABASE__URL` (a bus without a database is refused with exit 78). `RATATOSKR__BUS__NKEY_SEED_PATH` is the absolute path of the nkey seed (`/etc/ratatoskr/vault.nkey` on the deployment target; required for `tls://`). The seed is read at runtime and never logged.

Vault consumes the durable `ratatoskr_vault_backup_policy` on `ratatoskr_commands` (filter `cmd.vault.backup_policy.apply_requested.v1`). Edge provisions it; Vault verifies filter, acknowledgement policy and ack wait at startup and refuses to start when the durable is missing or differs, so start Edge first. Each command is applied through `policy_feed` and `reconcile::run_cycle`, recorded once in `git_vault.backup_policy_commands`, and answered by exactly one `vault.backup_policy.acknowledged.v1` that a relay publishes to `evt.vault.backup_policy.acknowledged.v1` with `Nats-Msg-Id`, marking the outbox row published only after the broker's `PubAck`. Input that can never be valid (not an envelope, another producer, a tenant on a catalog-wide command, an undecodable payload) is terminated; a storage failure is redelivered after 2 seconds.

When the broker connection drops, or the consumer or relay task ends for any reason, `/health/ready` fails on the `bus` check and the process drains and exits 1, so the supervisor restarts it. A `PubAck` timeout is indistinguishable from a permission denial: check the NATS server log for a `Publish Violation`. A relay that stays connected but cannot publish does not stop: once the oldest unpublished acknowledgement has failed three times or waited more than 300 seconds, `/health/ready` fails on the `bus_publish` check (the `bus` check keeps passing) and `vault_outbox_publications_total{outcome="failed"}` rises; the check passes again after a pass that leaves no failing acknowledgement. The process keeps retrying with its backoff and does not exit. `deploy/systemd/vault.conf.example` is the operator example for these keys (the operator listener `127.0.0.1:9570`, the bus URL, the seed path and a database URL placeholder); `services/vault/tests/boot.rs::the_shipped_example_loads` loads it, so it cannot rot. The permitted subjects are `deploy/nats/identity.conf`, a byte-equal copy of the VAULT stanza of `ratatoskr-platform/deploy/nats/ratatoskr.conf`.

## Git commands (runner, plan item 3)

`crates/gitrunner` owns every Git process. Operations are typed argument vectors against a closed `Subcommand` allowlist; there is no shell anywhere between intent and `exec`. The mirror command surface:

```text
git -c core.hooksPath=/dev/null clone --mirror <source-url> <confined-destination>
git -c core.hooksPath=/dev/null fetch <source-url> +refs/*:refs/*
git -c core.hooksPath=/dev/null fsck --full
git -c core.hooksPath=/dev/null rev-list [--all | --objects --all]
git -c core.hooksPath=/dev/null show-ref
git version
```

Every child also receives a constructed environment: minimal `PATH`, `HOME` inside the run directory, `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_SYSTEM=/dev/null`, `GIT_TERMINAL_PROMPT=0`, `GIT_ASKPASS=/dev/null`, `SSH_ASKPASS=/dev/null`, pager disabled, `LANG=C.UTF-8`. Nothing is inherited from Vault's own process.

Source URLs accept only `https` and `file` schemes and must not begin with `-`. Destinations resolve inside Vault-owned roots at use time; intermediate symlinks leaving a root are refused; mirror paths derive from internal target ids (`<root>/mirrors/<shard>/<id>.git`). Each invocation carries a wall-clock deadline and per-stream output caps; overruns SIGKILL the child's process group (safe `nix` wrappers — this workspace forbids `unsafe`). A nonzero `fsck` becomes `GitRunnerError::IntegrityCheckFailed` with a bounded redacted excerpt.

Credentials travel out of band through the Git credential-helper contract:

```text
git -c credential.helper=<path-to-git-credential-helper> <secret-file-path> fetch …
```

The helper binary (`ratatoskr-vault-gitrunner` ships it as `git-credential-helper`) reads an owner-only secret file inside an owner-only run directory and answers the credential protocol on stdout. Secrets never appear in argv or environment blocks; captured output is scanned against active secret material before leaving the runner; the secret file is deleted when the operation ends. The trade-off — a brief `0600` file instead of fd passing — is recorded in the change design because fd inheritance beyond stdio is not expressible under the `unsafe` ban.

LFS-enabled targets additionally use the absolute configured `git-lfs` binary through closed
version/fetch-all/list-all-long/fsck operations, a constructed environment, run-owned staging,
finite object/byte/deadline limits, and content-addressed object publication. Git-only targets never
spawn LFS. Local bundle creation uses the typed `git bundle create <confined-output> --all`
operation and streams completed staging artifacts into Vault-owned content-addressed BlobStore
storage. Restore adds only typed `init --bare`, local `bundle verify`, local bundle fetch,
`fsck --full`, `show-ref`, and verified LFS materialization; it enables only the `file` transport and
denies the source and live-mirror roots before process spawn.

## Verification and restore drills (plan item 6)

Every new current-version manifest is Ed25519-signed over deterministic unsigned JSON. Verification
re-hashes the stored manifest and every bundle, validates the trusted signature and bounded parent
BlobRef chain, and records all reached stages and timings. A successful verification may run a
restore drill in `SCRATCH_ROOT/runs/<drill-id>` using only the stored bundle. The drill reconstructs
an empty bare repository, checks connectivity, and compares the complete restored ref-name/OID set
to the manifest. Its UUID-owned scratch directory is removed; live mirror directories are denied
operands and are never cleanup targets.

The `RATATOSKR__VERIFICATION__*` section configures positive verification/drill frequencies, sample
size, aggregate scratch-byte budget, concurrency and per-drill timeout. Selection is deterministic;
due work that exceeds capacity or bytes is explicitly deferred, not reported as success or failure.
Signing seed diagnostics are structurally redacted and trusted public keys are explicit.

Terminal verification and drill reports are append-only rows. A failure enqueues
`vault.snapshot.verification_failed.v1` or `vault.restore.failed.v1` in the same PostgreSQL
transaction. No relay publishes these alert facts: the outbox is durable fleet evidence, not
a claim that an alert was delivered. The only event the relay publishes is the
backup-policy acknowledgement (see "Message bus: the policy lane" above).

## Off-host replicas (plan item 7)

Each `RATATOSKR__REPLICAS__TARGETS__<NAME>__*` section defines one explicit S3-compatible endpoint,
bucket, region, content-key prefix, required/enabled state, finite deadlines, object/backlog byte
ceilings, and concurrency. Access key, secret key, and optional session token are environment-only
secret values; Vault does not read provider profiles or metadata-service credentials. HTTPS is
mandatory except for loopback test endpoints.

Vault streams bundles and manifests with multipart upload, then performs a full GET and recomputes
the immutable size and SHA-256 before recording placement. Attempts and target observations are
append-only/current inventory in `schema.sql`; credentials and provider response text are never
persisted. Missing required placements degrade only the off-host component of snapshot health.
Local verification evidence and local operations continue, and the absent/oldest-first backlog is
bounded by item, byte, and independent worker-permit ceilings.

Drill policy can select `local`, `replica_preferred`, or `replica_required`. Replica bytes first land
in create-new drill-owned scratch files, are hashed, and are republished into a drill-local
content-addressed store before the existing network-disabled Git stages run. The report persists the
actual source target. `replica_required` never silently substitutes local bytes.

Recommended remote policy: use a dedicated bucket or prefix; permit only prefix-scoped bucket
listing plus object GET/PUT and multipart create/upload/list/abort operations. Enable provider-side
versioning, default encryption, and Object Lock/WORM where supported and operationally tested. An
incomplete-multipart cleanup rule is recommended, but its age must exceed Vault's longest attempt;
no lifecycle rule may expire completed objects before Vault retention authorizes deletion. Vault
does not create bucket policy or lifecycle rules. It deletes an exact replica key only through an
authorized retention plan, and a deployment that runs that stage also needs object DELETE on the
prefix. Before a deployment claims the single-host-loss gap is closed, run a real-provider smoke
test covering TLS, credentials, multipart behavior, re-download verification, and one replica-origin
restore drill.

## Local mirror lifecycle (plan item 4)

Set the `RATATOSKR__MIRROR__*` section only on a host that may execute mirror work. It requires two
distinct absolute roots, positive finite per-mirror and global byte budgets, and exactly four
concurrent-operation permits — the Pi deployment target has four CPU cores. Each operation takes
a durable reservation before Git starts. Refusal marks the target degraded and creates evidence;
it never prunes existing data. Initial clones use `WORK_ROOT/runs/<run-id>/` and rename only a
verified bare repository into `ROOT/mirrors/<shard>/<target-id>.git`. Cancellation cleans that
owned staging directory. Fetch cancellation retains the previous mirror and records a resumable
`fetch_pending` checkpoint. Clone and fetch both run fsck, show-ref, and object enumeration; an
integrity failure degrades the target without overwriting its prior successful observation.

## Tests

```bash
cargo test --workspace --locked          # unit + integration + the binary boot test
cargo test -p ratatoskr-vault-core       # configuration, state machine, manifests, retention; no database
cargo test -p ratatoskr-vault-gitrunner  # confinement, bounds, credentials, hostile repositories
```

The gitrunner suite needs no database and no network: fixtures are generated local repositories under temporary roots, and the bounds tests substitute a probe executable for the trusted Git binary path.

Integration tests create their own disposable databases (`vault_test_<uuid>`) against the server `VAULT_TEST_DATABASE_URL` names, apply the schema themselves, and drop them on success. A panicking test leaves its database behind on purpose, for post-mortem.

## Workflow

1. Start from versioned desired state; never infer policy from filesystem presence.
2. Treat every repository, ref, path, hook, filter, submodule, and object as hostile.
3. Produce immutable signed artifacts, re-hash stored bytes, and execute isolated restore drills.
4. Test interruption, retry, cancellation, quota, corruption, and deletion transitions as those features arrive.

Default tests use generated local repositories, never production credentials.

## What a clone needs before you plan a change

A change is planned with OpenSpec, which is a CLI a clone installs for itself. Use the version `.github/workflows/openspec.yml` pins, so your terminal and the gate answer the same:

```bash
npm install --global @fission-ai/openspec@1.10.0
```

Cross-repository behaviour lives in a store, and registering one is per-machine state that no repository can turn on for you — the same kind of step as `git config core.hooksPath .githooks`:

```bash
git clone git@github.com:po4yka/ratatoskr-workspace.git <path>
openspec store register <path> --id ratatoskr-workspace
```

`openspec doctor` reports whether both are in place.

## The Rust skills in this repository

`.agents/skills/` holds eighteen Rust skills vendored from `po4yka/rust-skills`, and `.claude/skills/` symlinks to them. Unlike the steps above this needs nothing from your machine: the files are in the tree, so a fresh clone already has them.

Update them with the catalogue and never by hand:

```bash
npx skills update
```

That rewrites `.agents/skills/` and `skills-lock.json` from the catalogue. Run it in one repository, read the diff, then apply the same change to every Ratatoskr repository whose stack is Rust. `ratatoskr-workspace/.github/workflows/drift.yml` fails when one copy differs from the others.
