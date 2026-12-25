//! The words of a notification about a failing backup.

#![allow(clippy::expect_used, reason = "assertions in a test binary")]

use ratatoskr_notification_contracts::{NotificationClass, NotificationRaised};
use ratatoskr_vault_core::alarm::{
    AlarmSubject, NOTIFICATION_SUBJECT, notification, replaced_history,
};
use ratatoskr_vault_core::error::FailureClass;
use uuid::Uuid;

/// Every class gives a valid event on the subject that the broker allows, and none of them says a
/// class code, an address or a path.
#[test]
fn every_failure_has_a_text_that_the_contract_accepts() {
    let user = Uuid::now_v7();
    let target = Uuid::now_v7();
    for class in FailureClass::ALL {
        for subject in [
            AlarmSubject::of(class, target, false),
            AlarmSubject::of(class, target, true),
            AlarmSubject::Many(class),
        ] {
            let event = notification(user, subject, class, Some("po4yka/ratatoskr-vault"))
                .expect("a valid event");
            assert_eq!(format!("evt.{}", event.event_type), NOTIFICATION_SUBJECT);
            let payload: NotificationRaised =
                serde_json::from_value(event.payload.clone().into()).expect("the payload");
            assert_eq!(payload.class, NotificationClass::BackupOutcome);
            assert_eq!(payload.recipient.to_string(), format!("user:{user}"));
            assert_eq!(event.tenant_id.as_ref(), Some(&payload.recipient));
            let text = format!("{:?} {:?}", payload.title, payload.message);
            for word in ["vault.", "://", "@", &target.to_string()] {
                assert!(!text.contains(word), "{class:?} says {word}: {text}");
            }
        }
    }
}

#[test]
fn a_replaced_history_names_the_snapshot_and_the_command_that_releases_it() {
    let (user, snapshot, pin) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
    // The longest owner and name that GitHub allows.
    let repository = format!("{}/{}", "o".repeat(39), "n".repeat(100));
    let event = replaced_history(user, Some(&repository), snapshot, pin).expect("a valid event");
    let payload: NotificationRaised =
        serde_json::from_value(event.payload.clone().into()).expect("the payload");
    let message = format!("{:?}", payload.message);
    assert!(message.contains(&snapshot.to_string()));
    assert!(message.contains(&format!("ratatoskr-vault unpin {pin}")));
}
