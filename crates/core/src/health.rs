//! What Vault may say about one target, decided from stored evidence only.

use crate::error::{FailureClass, FailureGroup};

/// The evidence of one target. A failure is that of the last run of the task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is one independent proof that the verdict reads"
)]
pub struct Evidence {
    /// Clone, fetch or snapshot.
    pub mirror_failure: Option<FailureClass>,
    /// The check of the stored bytes.
    pub verification_failure: Option<FailureClass>,
    /// The copy to a replica target.
    pub copy_failure: Option<FailureClass>,
    /// The restore drill.
    pub drill_failure: Option<FailureClass>,
    /// The deletion of snapshots that the retention rules released.
    pub retention_failure: Option<FailureClass>,
    /// The latest snapshot passed its last check.
    pub snapshot_verified: bool,
    /// The last drill of the target passed.
    pub drill_passed: bool,
    /// A configured and required replica target does not hold the latest snapshot yet. Without
    /// such a target nothing is missing: the configuration asks for the copy, not the policy.
    pub copy_missing: bool,
    /// The policy asks for data that no collector preserves.
    pub unsupported_collector: bool,
    /// The search for the wiki that the policy asks for.
    pub wiki_failure: Option<FailureClass>,
}

/// The verdict that becomes the state of the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Every proof that the policy asks for exists.
    Healthy,
    /// Nothing failed, and a proof is still to come.
    Pending,
    /// The policy is not satisfied, for this reason.
    Degraded(FailureClass),
}

/// Judges one target. Damaged bytes are named before any other reason, because they are the one
/// that no retry repairs.
#[must_use]
pub fn judge(evidence: &Evidence) -> Verdict {
    let failures = [
        evidence.mirror_failure,
        evidence.verification_failure,
        evidence.drill_failure,
        evidence.copy_failure,
        evidence.wiki_failure,
        evidence.retention_failure,
    ];
    let mut present = failures.into_iter().flatten();
    let damaged = failures
        .into_iter()
        .flatten()
        .find(|class| class.group() == FailureGroup::Integrity);
    if let Some(class) = damaged.or_else(|| present.next()) {
        return Verdict::Degraded(class);
    }
    if evidence.unsupported_collector {
        return Verdict::Degraded(FailureClass::CollectorUnsupported);
    }
    if !evidence.snapshot_verified || !evidence.drill_passed || evidence.copy_missing {
        return Verdict::Pending;
    }
    Verdict::Healthy
}
