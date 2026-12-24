# Vault data model

## Owned schema: `git_vault.*`

- `targets`, `desired_state_revisions`, source references, pin/retention/status.
- `target_users`, who may see a target, and `target_work`, what is due and what failed.
- `mirrors`, `sync_runs`, `mirror_lifecycle_runs`, `mirror_quota_reservations`.
- `snapshots`, `snapshot_artifacts`, `lfs_snapshot_objects`, `manifests`, `snapshot_pins`.
- `integrity_checks`, `restore_drills`, comparison results and SLA status.
- `storage_locations`, `replica_targets`, `replication_attempts`, `replica_placements`.
- `collector_runs` for the LFS and wiki collectors.
- `retention_policies`, `retention_evaluations`, `retention_candidates`, `tombstones`, `deletion_plans`, `deletion_stage_attempts`, `physical_object_claims`, `retention_audit`.
- `backup_policy_commands`, `outbox`, `inbox`, and `events` for the facts that are not published.

## Constraints

Source/target identity is stable and owner-scoped. Artifact hash/size/type/storage key is unique and immutable. Manifests reference exact artifact hashes and tool/policy versions. Successful mirror fetch does not set snapshot/restore success. Retention and deletion transitions are append-audited. Cross-schema writes/foreign keys are forbidden.

Filesystem paths are implementation details, validated and never public IDs. Credentials are encrypted secret references outside manifests/events.
