//! The `mirror` task: clone or fetch, snapshot what changed, check the new snapshot.

use std::path::Path;
use std::time::Duration;

use ratatoskr_vault_core::error::FailureClass;
use ratatoskr_vault_core::planner::{is_git_level, needs_lfs};
use ratatoskr_vault_core::target_state::TargetStatus;
use ratatoskr_vault_gitrunner::{Credentials, SourceUrl};
use ratatoskr_vault_persistence::{ClaimedWork, GoverningPolicy, WorkEnd, WorkTask};
use secrecy::ExposeSecret as _;
use uuid::Uuid;

use super::{JobFailure, Worker};
use crate::mirror_lifecycle::{LifecycleOutcome, MirrorRequest};
use crate::snapshot_lifecycle::SnapshotRequest;

/// The least that a run reserves. A bare repository of any size starts with some files, and a
/// fetch writes a new pack before it removes an old one.
const LEAST_RESERVATION: u64 = 256 * 1024 * 1024;

/// GitHub takes a token as the password of this user.
const TOKEN_USER: &str = "x-access-token";

/// Where the repository is, what opens it, and whether it is known to be closed without that.
struct Source {
    url: String,
    credentials: Option<Credentials>,
    private: bool,
}

/// The bytes that a run may write, and whether that is the most for one repository.
struct Reservation {
    bytes: u64,
    is_most: bool,
}

impl Worker {
    pub(super) async fn mirror(&self, work: &ClaimedWork) -> Result<WorkEnd, JobFailure> {
        let target_id = work.target_id;
        let database = &self.database;
        let Some(policy) = database.governing_policy(target_id).await? else {
            return Ok(WorkEnd::Succeeded {
                next: Duration::from_hours(24),
            });
        };
        let next = policy.cadence.interval();
        if !is_git_level(&policy.preservation_level) {
            // A pinned target whose policy ended keeps its snapshots, its checks and its drills.
            return Ok(WorkEnd::Succeeded { next });
        }
        let source = self.source(work, &policy).await?;
        let lfs = needs_lfs(&policy.preservation_level);
        let mut outcome = self.transfer(work, &policy, &source, lfs, false).await?;
        if outcome.has_blocked_refs() {
            // The refs that the source deleted go only after a checked snapshot has them.
            self.snapshot_and_check(work, &outcome).await?;
            outcome = self.transfer(work, &policy, &source, lfs, true).await?;
        }
        self.snapshot_and_check(work, &outcome).await?;
        if policy.include_wiki {
            // The run may have learned that the repository is private.
            let source = self.source(work, &policy).await?;
            let credentials = source.credentials.filter(|_| source.private);
            self.wiki
                .discover(target_id, &source.url, credentials)
                .await?;
        }
        Ok(WorkEnd::Succeeded { next })
    }

    /// Clones or fetches. A run that outgrew a guess of its size runs once more with all the room
    /// that a repository may have.
    async fn transfer(
        &self,
        work: &ClaimedWork,
        policy: &GoverningPolicy,
        source: &Source,
        lfs: bool,
        prune: bool,
    ) -> Result<LifecycleOutcome, JobFailure> {
        // The last run may have failed because its reservation was too small.
        let mut guess = work.consecutive_failures == 0;
        let mut outgrown = 0;
        loop {
            let room = self.reservation(work.target_id, policy, lfs, guess).await?;
            if room.bytes <= outgrown {
                return Err(FailureClass::QuotaExceeded.into());
            }
            let mut request = MirrorRequest::new(work.target_id, source.url.clone(), room.bytes)
                .with_credentials(source.credentials.clone(), source.private);
            if lfs {
                request = request.with_lfs();
            }
            if prune {
                request = request.pruning();
            }
            let outcome = self.lifecycle.run(request).await?;
            match outcome.failure_class() {
                // Another run took the room after the look at the budget.
                Some(_) if outcome.is_not_admitted() => return Err(JobFailure::Wait),
                None => return Ok(outcome),
                Some(FailureClass::QuotaExceeded) if room.is_most => {
                    return Err(FailureClass::RepositoryTooLarge.into());
                }
                Some(FailureClass::QuotaExceeded) if guess => {
                    guess = false;
                    outgrown = room.bytes;
                }
                Some(class) => return Err(class.into()),
            }
        }
    }

    /// The address and the credential, or the reason why Vault cannot ask the provider at all.
    async fn source(
        &self,
        work: &ClaimedWork,
        policy: &GoverningPolicy,
    ) -> Result<Source, JobFailure> {
        let repository = policy.source.as_ref().ok_or(FailureClass::SourceUnknown)?;
        let mut url = repository.url(&self.settings.provider);
        let (is_wiki, private) = self.database.target_access(work.target_id).await?;
        if is_wiki {
            let wiki = SourceUrl::parse(&url)
                .and_then(|parent| parent.wiki_sibling())
                .map_err(|_| FailureClass::UnsupportedSource)?;
            wiki.as_str().clone_into(&mut url);
        }
        let token = self.settings.git.github_token.as_ref();
        if private && token.is_none() {
            return Err(FailureClass::AuthRequired.into());
        }
        Ok(Source {
            url,
            credentials: token.map(|token| Credentials {
                username: TOKEN_USER.to_owned(),
                password: token.expose_secret().to_owned(),
            }),
            private,
        })
    }

    /// The bytes to reserve. Waits while other runs hold the room that is left.
    async fn reservation(
        &self,
        target_id: Uuid,
        policy: &GoverningPolicy,
        lfs: bool,
        guess: bool,
    ) -> Result<Reservation, JobFailure> {
        let most = self.settings.mirror.per_mirror_max_bytes;
        let stage = match &self.settings.lfs {
            Some(config) if lfs => config.stage_max_bytes,
            _ => 0,
        };
        let git_most = most.saturating_sub(stage);
        let current = self.database.target_mirror(target_id).await?;
        let expected = match (current, policy.size_hint_bytes) {
            _ if !guess => git_most,
            (Some((_mirror, bytes)), _) if bytes > 0 => bytes.saturating_mul(2),
            (_, Some(hint)) => hint.saturating_mul(4),
            (_, None) => git_most,
        };
        let (stored, committed) = self.database.other_mirror_bytes(target_id).await?;
        let room = |others: u64| {
            let all = self.settings.mirror.global_max_bytes;
            all.saturating_sub(others).saturating_sub(stage)
        };
        // A smaller reservation lets a small repository in when little is left. The transfer stops
        // at it, so the budget holds either way.
        let disk = self
            .free_disk(&[&self.settings.mirror.root, &self.settings.mirror.work_root])?
            .saturating_sub(stage);
        let running = committed.saturating_sub(stored);
        let wanted = expected
            .min(room(stored))
            .min(disk)
            .max(LEAST_RESERVATION)
            .min(git_most);
        if wanted > disk {
            return Err(FailureClass::DiskFull.into());
        }
        let must_wait = wanted > room(committed) && wanted <= room(stored);
        if must_wait || wanted > disk.saturating_sub(running) {
            return Err(JobFailure::Wait);
        }
        if wanted > room(stored) {
            return Err(FailureClass::QuotaExceeded.into());
        }
        Ok(Reservation {
            bytes: wanted,
            is_most: wanted == git_most,
        })
    }

    /// Tells the users when the source has no commit of the history that it had before. A look that
    /// fails holds no snapshot back.
    async fn look_at_history(&self, target_id: Uuid, mirror: &Path) -> Result<(), JobFailure> {
        match self.snapshots.first_commits(mirror).await {
            Ok(commits) if commits.is_empty() => {}
            Ok(commits) => {
                if self.database.note_history(target_id, &commits).await? {
                    tracing::warn!(target = %target_id, "the source replaced its whole history");
                }
            }
            Err(failure) => {
                tracing::warn!(target = %target_id, %failure, "the history was not compared");
            }
        }
        Ok(())
    }

    /// Builds a snapshot when the refs changed, and checks it. The mirror is ready before and the
    /// target is in `verifying` after.
    async fn snapshot_and_check(
        &self,
        work: &ClaimedWork,
        outcome: &LifecycleOutcome,
    ) -> Result<(), JobFailure> {
        let target_id = work.target_id;
        let database = &self.database;
        let mirror = self.lifecycle.mirror_path(target_id)?;
        let refs = self
            .snapshots
            .mirror_ref_digest(&mirror)
            .await
            .map_err(|failure| failure.class)?;
        let lfs = outcome.lfs().map(|collected| collected.evidence.clone());
        let preserved = database
            .latest_snapshot(target_id)
            .await?
            .is_some_and(|latest| {
                latest.ref_set_sha256 == refs
                    && latest.includes_lfs == lfs.is_some()
                    && latest.check_passed == Some(true)
            });
        if preserved {
            database
                .set_target_status(target_id, TargetStatus::Snapshotting, None)
                .await?;
            database
                .set_target_status(target_id, TargetStatus::Verifying, None)
                .await?;
            return Ok(());
        }
        self.look_at_history(target_id, &mirror).await?;
        let (mirror_id, mirror_bytes) = database
            .target_mirror(target_id)
            .await?
            .ok_or(FailureClass::DependencyUnavailable)?;
        // A full bundle is one pack of what the mirror holds, so the mirror bounds its size.
        let stored = database.stored_snapshot_bytes().await?;
        let room = self.settings.snapshots.global_max_bytes;
        let _share = self
            .new_snapshots
            .take(mirror_bytes, room.saturating_sub(stored))?;
        let _disk = self.take_snapshot_disk(mirror_bytes)?;
        database
            .set_target_status(target_id, TargetStatus::Snapshotting, None)
            .await?;
        let built = self
            .snapshots
            .snapshot(
                SnapshotRequest {
                    target_id,
                    mirror_id,
                    mirror_lifecycle_run_id: outcome.run_id(),
                },
                &mirror,
                lfs,
            )
            .await
            .map_err(|failure| {
                tracing::warn!(target = %target_id, %failure, "no snapshot was recorded");
                failure.class
            })?;
        database
            .set_target_status(target_id, TargetStatus::Verifying, None)
            .await?;
        self.check_snapshot(built.snapshot_id).await?;
        database.bring_forward(target_id, WorkTask::Copy).await?;
        Ok(())
    }
}
