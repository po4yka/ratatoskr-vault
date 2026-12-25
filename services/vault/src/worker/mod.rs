//! The worker: it reads due work from the database and runs it, one lease for each run.
//!
//! The loop claims, the jobs do the Git and storage work, and [`Database::finish_work`] stores the
//! result, the next time and the state of the target together. Nothing about planned work lives in
//! memory, so a restart continues where the database says.

mod evidence;
mod mirror;
mod retention;
mod settings;
mod space;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ratatoskr_service_runtime::{Attempt, BoxError, Supervisor};
use ratatoskr_vault_blobstore::LocalBlobStore;
use ratatoskr_vault_blobstore::replica::ABORT_TIMEOUT;
use ratatoskr_vault_core::error::{FailureClass, VaultError};
use ratatoskr_vault_http::RuntimeState;
use ratatoskr_vault_persistence::{ClaimedWork, Database, WorkEnd, WorkTask};
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use self::settings::Replica;
pub use self::settings::WorkerSettings;
use crate::mirror_lifecycle::MirrorLifecycle;
use crate::restore_verification::ArtifactVerifier;
use crate::snapshot_lifecycle::SnapshotLifecycle;
use crate::wiki::WikiCoordinator;

/// The name of the supervised task and of its readiness check.
const COMPONENT: &str = "worker";

/// How long a job waits when other jobs hold the room that it needs.
const WAIT_FOR_ROOM: Duration = Duration::from_mins(5);

/// How long Vault asks the provider for nothing after it refused a call as one too many.
const QUIET_AFTER_RATE_LIMIT: Duration = Duration::from_mins(15);

/// How often the ids of users go that no alarm needs any more.
const TIDY_EVERY: Duration = Duration::from_mins(1);

/// Everything that a job needs. The jobs share it.
#[derive(Debug)]
struct Worker {
    database: Database,
    settings: WorkerSettings,
    store: LocalBlobStore,
    lifecycle: MirrorLifecycle,
    snapshots: SnapshotLifecycle,
    verifier: ArtifactVerifier,
    wiki: WikiCoordinator,
    replicas: Vec<Replica>,
    /// One target at a time copies: more would only share the same line, and a slow line must not
    /// take the jobs of the mirrors.
    copies: Arc<Semaphore>,
    drills: Arc<Semaphore>,
    scratch: Budget,
    new_snapshots: Budget,
    snapshot_disk: Budget,
    quiet_until: Mutex<Instant>,
}

/// Starts the worker as supervised background work.
///
/// The returned task ends after [`RuntimeState::stop`] is cancelled, when every job has stopped or
/// `window` has passed.
pub fn start(
    database: Database,
    settings: WorkerSettings,
    state: &RuntimeState,
    window: Duration,
) -> JoinHandle<()> {
    let mut tasks = Supervisor::new(state.components().clone(), state.stop().clone());
    tasks.spawn(COMPONENT, move |attempt| {
        let database = database.clone();
        let settings = settings.clone();
        async move {
            let worker = Arc::new(Worker::build(database, settings).await?);
            worker.run(attempt).await
        }
    });
    let stop = state.stop().clone();
    tokio::spawn(async move {
        stop.cancelled().await;
        if let Err(error) = tasks.drain(window).await {
            tracing::warn!(%error, "the worker was aborted at the end of its window");
        }
    })
}

impl Worker {
    async fn run(self: Arc<Self>, attempt: Attempt) -> Result<(), BoxError> {
        let owner = Uuid::now_v7();
        // Cancelled at the shutdown, and also when this attempt is dropped: a job runs on a thread
        // of its own and would not notice that.
        let stop = attempt.shutdown.child_token();
        let _stop_jobs = stop.clone().drop_guard();
        let mut jobs = JoinSet::new();
        let mut alone = false;
        let mut tidy_at = Instant::now();
        while !stop.is_cancelled() {
            if tidy_at <= Instant::now() {
                tidy_at = Instant::now() + TIDY_EVERY;
                if let Err(error) = self.database.tidy_alarms().await {
                    tracing::warn!(?error, "the finished alarms could not be removed");
                }
            }
            match self.fill(owner, &mut alone, &mut jobs, &stop).await {
                Ok(()) => attempt.component.ready(),
                Err(error) => {
                    // The jobs go on: a lease outlives a short outage of the database.
                    attempt.component.down("database_unavailable");
                    tracing::warn!(?error, "the worker could not read its work");
                }
            }
            tokio::select! {
                () = stop.cancelled() => {}
                Some(_ended) = jobs.join_next() => {}
                () = tokio::time::sleep(self.settings.poll) => {}
            }
        }
        while jobs.join_next().await.is_some() {}
        Ok(())
    }

    /// Recovers what a dead process left and starts jobs while there is work and room.
    async fn fill(
        self: &Arc<Self>,
        owner: Uuid,
        alone: &mut bool,
        jobs: &mut JoinSet<()>,
        stop: &CancellationToken,
    ) -> Result<(), VaultError> {
        let recovered = self.database.recover_expired_work().await?;
        if recovered > 0 {
            tracing::warn!(recovered, "work of a process that stopped was recovered");
        }
        if !*alone {
            // The previous process may still run through its grace window. Its files and its share
            // of the budgets are not ours until its leases end.
            if self.database.other_worker_is_live(owner).await? {
                return Ok(());
            }
            self.remove_leftovers().await;
            *alone = true;
        }
        while jobs.len() < self.settings.max_jobs {
            let tasks = self.open_tasks();
            let Some(work) = self
                .database
                .claim_work(owner, self.settings.lease, &tasks)
                .await?
            else {
                break;
            };
            // Taken here and not in the job, so that the next claim already counts this one.
            let permit = match work.task {
                WorkTask::Copy => Arc::clone(&self.copies).try_acquire_owned().ok(),
                WorkTask::Drill => Arc::clone(&self.drills).try_acquire_owned().ok(),
                _ => None,
            };
            let job = Arc::clone(self).hold_and_run(work, stop.child_token());
            jobs.spawn(async move {
                let _permit = permit;
                job.await;
            });
        }
        Ok(())
    }

    /// The tasks that may start now.
    fn open_tasks(&self) -> Vec<WorkTask> {
        let limited = *self.quiet_until() > Instant::now();
        let copies = self.copies.available_permits() > 0;
        let drills = self.drills.available_permits() > 0;
        WorkTask::ALL
            .into_iter()
            .filter(|task| match task {
                WorkTask::Mirror => !limited,
                WorkTask::Copy => copies,
                WorkTask::Drill => drills,
                _ => true,
            })
            .collect()
    }

    fn quiet_until(&self) -> std::sync::MutexGuard<'_, Instant> {
        self.quiet_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs one job under its lease and stores how it ended.
    async fn hold_and_run(self: Arc<Self>, work: ClaimedWork, stop: CancellationToken) {
        let target = work.target_id;
        let task = work.task.as_str();
        tracing::info!(%target, task, "work started");
        let shutdown = stop.clone();
        let cancel = stop.child_token();
        let running = self.run_blocking(work, cancel.clone());
        let ended = tokio::select! {
            ended = running => ended,
            () = self.keep_lease(&work, &cancel) => None,
        };
        let stored = match ended {
            Some(end) => {
                if let WorkEnd::Failed(class) = end {
                    if class == FailureClass::RateLimited {
                        // The limit holds for the whole host address, not for this repository.
                        *self.quiet_until() = Instant::now() + QUIET_AFTER_RATE_LIMIT;
                    }
                    tracing::warn!(%target, task, class = class.code(), "work failed");
                } else {
                    tracing::info!(%target, task, "work ended");
                }
                self.database.finish_work(&work, end).await
            }
            None if shutdown.is_cancelled() => self.database.hand_back_work(&work).await,
            None => {
                tracing::warn!(%target, task, "the lease was lost and the work stopped");
                Ok(())
            }
        };
        if let Err(error) = stored {
            // The lease expires and the recovery ends the run as an interruption.
            tracing::error!(%target, task, ?error, "the result of the work could not be stored");
        }
    }

    /// Runs the job on a thread of its own, because it hashes and copies whole artifacts. Returns
    /// nothing when it was cancelled.
    async fn run_blocking(
        self: &Arc<Self>,
        work: ClaimedWork,
        cancel: CancellationToken,
    ) -> Option<WorkEnd> {
        let worker = Arc::clone(self);
        let runtime = tokio::runtime::Handle::current();
        // A copy sees the same token and aborts its uploads first. Every other job is just dropped.
        let last_words = match work.task {
            WorkTask::Copy => ABORT_TIMEOUT,
            _ => Duration::ZERO,
        };
        let job = tokio::task::spawn_blocking(move || {
            runtime.block_on(async move {
                let stopped = async {
                    cancel.cancelled().await;
                    tokio::time::sleep(last_words).await;
                };
                tokio::select! {
                    biased;
                    () = stopped => None,
                    end = worker.job(&work, &cancel) => (!cancel.is_cancelled()).then_some(end),
                }
            })
        });
        match job.await {
            Ok(end) => end,
            Err(error) => {
                tracing::error!(%error, "a job panicked");
                Some(WorkEnd::Failed(FailureClass::DependencyUnavailable))
            }
        }
    }

    /// Prolongs the lease until it is lost, then cancels the job. It never ends by itself, so the
    /// job always has the last word.
    async fn keep_lease(&self, work: &ClaimedWork, cancel: &CancellationToken) {
        let mut held_since = Instant::now();
        loop {
            tokio::time::sleep(self.settings.lease / 4).await;
            match self.database.renew_work(work, self.settings.lease).await {
                Ok(true) => held_since = Instant::now(),
                Err(_) if held_since.elapsed() < self.settings.lease => {}
                Ok(false) | Err(_) => {
                    cancel.cancel();
                    std::future::pending::<()>().await;
                }
            }
        }
    }

    async fn job(&self, work: &ClaimedWork, cancel: &CancellationToken) -> WorkEnd {
        let result = match work.task {
            WorkTask::Mirror => self.mirror(work).await,
            WorkTask::Verify => self.verify(work).await,
            WorkTask::Copy => self.copy(work, cancel).await,
            WorkTask::Drill => self.drill(work).await,
            WorkTask::Retention => self.retention(work).await,
        };
        result.unwrap_or_else(|failure| match failure {
            JobFailure::Class(class) => WorkEnd::Failed(class),
            // The policy withdrew the target during the run. The state belongs to the policy now.
            JobFailure::Withdrawn => WorkEnd::Later {
                next: Duration::from_hours(1),
            },
            JobFailure::Wait => WorkEnd::Later {
                next: WAIT_FOR_ROOM,
            },
        })
    }
}

/// Bytes that running jobs will write. The database counts only what is finished.
#[derive(Debug, Default)]
struct Budget(Mutex<u64>);

impl Budget {
    /// Takes the bytes while all running jobs stay within `limit`, or says why not.
    fn take(&self, bytes: u64, limit: u64) -> Result<Share<'_>, JobFailure> {
        if bytes > limit {
            return Err(FailureClass::QuotaExceeded.into());
        }
        let mut used = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let wanted = used.saturating_add(bytes);
        if wanted > limit {
            return Err(JobFailure::Wait);
        }
        *used = wanted;
        Ok(Share {
            budget: self,
            bytes,
        })
    }
}

/// The bytes of one running job. They return when it ends.
struct Share<'a> {
    budget: &'a Budget,
    bytes: u64,
}

impl Drop for Share<'_> {
    fn drop(&mut self) {
        let mut used = self.budget.0.lock().unwrap_or_else(PoisonError::into_inner);
        *used = used.saturating_sub(self.bytes);
    }
}

/// Why a job has no result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobFailure {
    /// It failed for this reason.
    Class(FailureClass),
    /// The database refused a move, because the policy moved the target first.
    Withdrawn,
    /// Other jobs hold the room that this one needs.
    Wait,
}

impl From<FailureClass> for JobFailure {
    fn from(class: FailureClass) -> Self {
        Self::Class(class)
    }
}

impl From<VaultError> for JobFailure {
    fn from(error: VaultError) -> Self {
        match error {
            VaultError::IllegalTransition { .. } => Self::Withdrawn,
            VaultError::InvalidDelivery {
                field: "source_url",
            } => Self::Class(FailureClass::UnsupportedSource),
            _ => Self::Class(FailureClass::DependencyUnavailable),
        }
    }
}
