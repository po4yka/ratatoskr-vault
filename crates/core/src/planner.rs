//! The pure reconciliation planner: desired state in, work items out.
//!
//! `plan()` is `f(desired, observed) -> ReconciliationPlan`: no I/O, no clock, no database. The
//! service moves the state at once and hands the Git and storage work to its worker.

use crate::collectors::UnsupportedCollector;
use crate::delivery::ValidatedDelivery;
use crate::target_state::TargetStatus;

/// One unit of reconciliation work the planner proposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum WorkItem {
    /// Create the target and bring it under management from scratch.
    Enroll,
    /// Withdraw an actively managed target whose governing policy became inactive.
    Exclude,
    /// Return an excluded target to management under a renewed active policy.
    Reactivate,
    /// Persist evidence that the newest revision was seen; desired and observed already agree,
    /// so no state change is proposed.
    RecordRevisionOnly,
    /// Clone or fetch the mirror and snapshot what changed.
    MirrorAndSnapshot,
    /// Check the stored bytes of the snapshots again.
    Verify,
    /// Copy the artifacts to the replica targets.
    Copy,
    /// Restore a snapshot into an empty directory.
    RestoreDrill,
}

/// The work of a target that is preserved with Git. Each item then runs whenever it is due.
const PRESERVATION: [WorkItem; 4] = [
    WorkItem::MirrorAndSnapshot,
    WorkItem::Verify,
    WorkItem::Copy,
    WorkItem::RestoreDrill,
];

/// Whether a preservation level is satisfied by a Git mirror.
#[must_use]
pub fn is_git_level(preservation_level: &str) -> bool {
    matches!(
        preservation_level,
        "git_mirror" | "git_mirror_with_lfs" | "complete_archive"
    )
}

/// Whether a preservation level needs the Git LFS objects.
#[must_use]
pub fn needs_lfs(preservation_level: &str) -> bool {
    matches!(
        preservation_level,
        "git_mirror_with_lfs" | "complete_archive"
    )
}

/// A recorded disagreement between governing desire and observed state that the planner
/// deliberately leaves unactioned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Divergence {
    /// What disagrees, using the closed divergence vocabulary.
    pub kind: DivergenceKind,
}

/// The closed vocabulary of deliberate non-actions the planner records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DivergenceKind {
    /// The governing policy withdrew, but the pinned target keeps its protection: exclusion is
    /// blocked and the disagreement stays observable instead of being silently dropped.
    PinnedWithdrawal,
    /// A desired provider collector is known but has not been separately approved for execution.
    UnsupportedCollector(UnsupportedCollector),
}

/// The planner's complete proposal for one convergence pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconciliationPlan {
    /// Work items in proposal order.
    pub items: Vec<WorkItem>,
    /// Disagreements recorded instead of acted on.
    pub divergences: Vec<Divergence>,
}

/// Plans the work that moves actual state toward the governing desired state.
///
/// Branches arrive with their tests. With no observed target, only an active policy — a
/// `preservation_level` other than `none` — enrolls one. A governing `none` withdraws an
/// unpinned target; a pinned one survives with its disagreement recorded as a [`Divergence`],
/// never silently dropped. An omitted `pinned` flag resolves to unpinned, the same default the
/// validation boundary documents for its consumers.
#[must_use]
pub fn plan(desired: &ValidatedDelivery, observed: Option<TargetStatus>) -> ReconciliationPlan {
    let pinned = matches!(desired.pinned, Some(true));
    let withdrawn = desired.preservation_level == "none";
    let mut items = Vec::new();
    let mut divergences = Vec::new();
    if matches!(desired.include_releases, Some(true)) {
        divergences.push(Divergence {
            kind: DivergenceKind::UnsupportedCollector(UnsupportedCollector::Releases),
        });
    }
    if matches!(desired.include_issues, Some(true)) {
        divergences.push(Divergence {
            kind: DivergenceKind::UnsupportedCollector(UnsupportedCollector::Issues),
        });
    }
    match observed {
        None if !withdrawn => items.push(WorkItem::Enroll),
        Some(TargetStatus::Excluded) if withdrawn => {}
        Some(_) if withdrawn => {
            if pinned {
                divergences.push(Divergence {
                    kind: DivergenceKind::PinnedWithdrawal,
                });
            } else {
                items.push(WorkItem::Exclude);
            }
        }
        Some(TargetStatus::Excluded) => items.push(WorkItem::Reactivate),
        None | Some(TargetStatus::Paused | TargetStatus::Deleting | TargetStatus::Deleted) => {}
        Some(_) if is_git_level(&desired.preservation_level) => items.extend(PRESERVATION),
        Some(_) => items.push(WorkItem::RecordRevisionOnly),
    }
    ReconciliationPlan { items, divergences }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::RepositoryFacts;

    fn active_policy() -> ValidatedDelivery {
        ValidatedDelivery {
            preservation_level: "git_mirror".to_owned(),
            pinned: Some(false),
            include_wiki: Some(false),
            include_releases: Some(false),
            include_issues: Some(false),
            correlation_id: "corr-enroll".to_owned(),
            policy_revision: Some(1),
            repository: RepositoryFacts::default(),
        }
    }

    #[test]
    fn first_active_policy_enrolls_a_new_target() {
        let plan = plan(&active_policy(), None);

        assert_eq!(plan.items, vec![WorkItem::Enroll]);
    }

    #[test]
    fn none_policy_excludes_unpinned_active_target() {
        let mut withdrawal = active_policy();
        withdrawal.preservation_level = "none".to_owned();

        let plan = plan(&withdrawal, Some(TargetStatus::Ready));

        assert_eq!(plan.items, vec![WorkItem::Exclude]);
    }

    #[test]
    fn pinned_target_survives_withdrawal() {
        let mut withdrawal = active_policy();
        withdrawal.preservation_level = "none".to_owned();
        withdrawal.pinned = Some(true);

        let plan = plan(&withdrawal, Some(TargetStatus::Ready));

        assert_eq!(plan.items, Vec::<WorkItem>::new());
        assert_eq!(
            plan.divergences,
            vec![Divergence {
                kind: DivergenceKind::PinnedWithdrawal
            }]
        );
    }

    #[test]
    fn excluded_target_reactivates_on_new_active_policy() {
        let plan = plan(&active_policy(), Some(TargetStatus::Excluded));

        assert_eq!(plan.items, vec![WorkItem::Reactivate]);
    }

    #[test]
    fn a_level_without_git_records_evidence_only() {
        let mut metadata = active_policy();
        metadata.preservation_level = "metadata_only".to_owned();

        let plan = plan(&metadata, Some(TargetStatus::Requested));

        assert_eq!(plan.items, vec![WorkItem::RecordRevisionOnly]);
    }

    #[test]
    fn a_git_level_proposes_the_whole_preservation_in_every_managed_state() {
        for level in ["git_mirror", "git_mirror_with_lfs", "complete_archive"] {
            for status in [
                TargetStatus::Requested,
                TargetStatus::Ready,
                TargetStatus::Healthy,
                TargetStatus::Degraded,
            ] {
                let mut policy = active_policy();
                policy.preservation_level = level.to_owned();
                assert_eq!(plan(&policy, Some(status)).items, PRESERVATION);
            }
        }
    }

    #[test]
    fn withdrawal_of_an_excluded_target_and_a_stopped_target_need_no_work() {
        let mut withdrawal = active_policy();
        withdrawal.preservation_level = "none".to_owned();
        assert_eq!(
            plan(&withdrawal, Some(TargetStatus::Excluded)).items,
            Vec::new()
        );

        for status in [
            TargetStatus::Paused,
            TargetStatus::Deleting,
            TargetStatus::Deleted,
        ] {
            assert_eq!(plan(&active_policy(), Some(status)).items, Vec::new());
        }
    }
}
