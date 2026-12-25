//! The verdict about one target: `healthy` needs every proof that the policy asks for.

use ratatoskr_vault_core::error::FailureClass;
use ratatoskr_vault_core::health::{Evidence, Verdict, judge};

/// Everything is proven.
fn proven() -> Evidence {
    Evidence {
        mirror_failure: None,
        verification_failure: None,
        copy_failure: None,
        drill_failure: None,
        retention_failure: None,
        snapshot_verified: true,
        drill_passed: true,
        copy_missing: false,
        unsupported_collector: false,
        wiki_failure: None,
    }
}

#[test]
fn a_target_with_every_proof_is_healthy() {
    assert_eq!(judge(&proven()), Verdict::Healthy);
}

#[test]
fn a_missing_proof_is_pending_and_never_healthy() {
    for evidence in [
        Evidence {
            snapshot_verified: false,
            ..proven()
        },
        Evidence {
            drill_passed: false,
            ..proven()
        },
        Evidence {
            copy_missing: true,
            ..proven()
        },
    ] {
        assert_eq!(judge(&evidence), Verdict::Pending, "{evidence:?}");
    }
}

#[test]
fn a_failure_of_any_task_degrades_the_target_and_damaged_bytes_come_first() {
    let transient = Some(FailureClass::RemoteUnavailable);
    for evidence in [
        Evidence {
            mirror_failure: transient,
            ..proven()
        },
        Evidence {
            verification_failure: transient,
            ..proven()
        },
        Evidence {
            copy_failure: transient,
            ..proven()
        },
        Evidence {
            drill_failure: transient,
            ..proven()
        },
        Evidence {
            wiki_failure: transient,
            ..proven()
        },
    ] {
        assert_eq!(
            judge(&evidence),
            Verdict::Degraded(FailureClass::RemoteUnavailable)
        );
    }
    let both = Evidence {
        mirror_failure: transient,
        drill_failure: Some(FailureClass::RestoreDrillFailed),
        ..proven()
    };
    assert_eq!(
        judge(&both),
        Verdict::Degraded(FailureClass::RestoreDrillFailed)
    );
}

#[test]
fn a_collector_that_vault_does_not_have_keeps_the_policy_unsatisfied() {
    let evidence = Evidence {
        unsupported_collector: true,
        ..proven()
    };
    assert_eq!(
        judge(&evidence),
        Verdict::Degraded(FailureClass::CollectorUnsupported)
    );
}
