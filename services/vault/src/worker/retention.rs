//! The `retention` task: plan the deletion of the snapshots that the rules release, and delete those
//! whose grace has ended. It never touches a mirror.

use std::time::Duration;

use ratatoskr_vault_core::error::FailureClass;
use ratatoskr_vault_persistence::{ClaimedWork, WorkEnd};

use super::{JobFailure, Worker};
use crate::retention::{RetentionPlanOutcome, RetentionWorker, RetentionWorkerSettings};

/// The longest time between two passes for a target.
const LOOK_AGAIN: Duration = Duration::from_hours(24);

/// How long one deleted object may take before another run may try it again.
const STAGE_LEASE: Duration = Duration::from_mins(10);

impl Worker {
    pub(super) async fn retention(&self, work: &ClaimedWork) -> Result<WorkEnd, JobFailure> {
        let pass = self
            .database
            .apply_retention(work.target_id, self.settings.retention)
            .await?;
        let executor = RetentionWorker::new(
            self.database.clone(),
            self.store.clone(),
            self.replicas
                .iter()
                .map(|replica| (replica.id, replica.store.clone()))
                .collect(),
            RetentionWorkerSettings {
                lease: STAGE_LEASE,
                mirror_root: self.settings.mirror.root.clone(),
            },
        );
        let mut failed = None;
        for plan_id in pass.due {
            if executor.run_plan(plan_id).await == RetentionPlanOutcome::Failed {
                let plan = self.database.deletion_execution_plan(plan_id).await?;
                let class = if plan.status == "replica_deleting" {
                    FailureClass::RemoteUnavailable
                } else {
                    FailureClass::DependencyUnavailable
                };
                tracing::warn!(target = %work.target_id, %plan_id, "a deletion did not end");
                failed = failed.or(Some(class));
            }
        }
        if let Some(class) = failed {
            return Err(class.into());
        }
        Ok(WorkEnd::Succeeded {
            next: pass.next.map_or(LOOK_AGAIN, |next| next.min(LOOK_AGAIN)),
        })
    }
}
