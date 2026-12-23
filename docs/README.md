# Vault documentation

- `ARCHITECTURE.md` — desired-state, mirror, snapshot, verification, restore, and retention architecture.
- `REQUIREMENTS.md` — backup and restore requirements.
- `DOMAIN.md` — targets, mirrors, snapshots, manifests, drills, and deletion.
- `INTERFACES.md` — desired-state events, Git runner, BlobStore, and result contracts.
- `DATA_MODEL.md` — `git_vault` schema and storage layout metadata.
- `THREAT_MODEL.md` — hostile repository, process, storage, and deletion risks.
- `TESTING.md` — generated repos, corruption, interruption, and restore tests.
- `ENGINEERING_RULES.md` — the detailed rules per subsystem that `AGENTS.md` points to.
- `IMPLEMENTATION_PLAN.md` — ordered preservation vertical slices.
- `specs/` — what each capability does today, one file per capability.
- `adr/README.md` — decision process.

Root: `README.md`, `AGENTS.md`, `DEVELOPMENT.md`, `SECURITY.md`.
