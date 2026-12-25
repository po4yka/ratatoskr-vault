//! What a user hears of a backup that fails: about which cause, after how many failures, and in
//! which words.
//!
//! Every text comes from this file and from the checked owner and name of the repository. No
//! address, no path and no text of Git, GitHub or S3 can get into it.

pub use ratatoskr_event_envelope::EventEnvelope;
use ratatoskr_event_envelope::{EnvelopeSchemaVersion, EventPayload as _, ProducerName};
use ratatoskr_identifiers::{
    EntityRef, EventId, Extensions, NotificationId, SafeMessage, TenantRef, WireTimestamp,
};
use ratatoskr_notification_contracts::{
    NOTIFICATION_CLASS_REGISTRY_VERSION, NotificationClass, NotificationRaised,
};
use uuid::Uuid;

use crate::error::{FailureClass, FailureGroup};

/// The subject on which the notification is published.
pub const NOTIFICATION_SUBJECT: &str = "evt.platform.notification.raised.v1";

/// How many targets of one class are told by name before one notification speaks for the rest.
pub const NAMED_TARGETS: i64 = 5;

/// What one notification is about. A user hears of one subject once until it is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlarmSubject {
    /// This one target.
    Target(Uuid),
    /// More targets than [`NAMED_TARGETS`] that fail with the same class.
    Many(FailureClass),
    /// GitHub does not answer.
    Source,
    /// GitHub asks for a login that Vault does not have, or refuses the one that it has.
    Login,
    /// The S3 storage does not answer or refuses.
    Replica,
    /// The local disk is full.
    Disk,
    /// The storage that Vault may use is spent.
    Quota,
    /// The policy does not say where the repositories are.
    Address,
    /// The policy asks for data that this Vault does not collect.
    Collector,
    /// Vault itself does not work as it should.
    Vault,
}

impl AlarmSubject {
    /// The subject of a failure. `off_host` tells the storage of the copies from GitHub.
    #[must_use]
    pub const fn of(class: FailureClass, target: Uuid, off_host: bool) -> Self {
        match class {
            FailureClass::RemoteUnavailable
            | FailureClass::RateLimited
            | FailureClass::AuthRequired
                if off_host =>
            {
                Self::Replica
            }
            FailureClass::RemoteUnavailable | FailureClass::RateLimited => Self::Source,
            FailureClass::AuthRequired => Self::Login,
            FailureClass::DiskFull => Self::Disk,
            FailureClass::QuotaExceeded => Self::Quota,
            FailureClass::SourceUnknown => Self::Address,
            FailureClass::CollectorUnsupported => Self::Collector,
            FailureClass::DependencyUnavailable | FailureClass::Interrupted => Self::Vault,
            FailureClass::RepositoryUnavailable
            | FailureClass::RepositoryTooLarge
            | FailureClass::UnsupportedSource
            | FailureClass::MirrorCorruption
            | FailureClass::ArtifactVerificationFailed
            | FailureClass::ManifestMismatch
            | FailureClass::LfsIncomplete
            | FailureClass::OffsiteMismatch
            | FailureClass::RestoreDrillFailed
            | FailureClass::UnsafePath => Self::Target(target),
        }
    }

    /// The stored word.
    #[must_use]
    pub fn key(self) -> String {
        match self {
            Self::Target(target) => format!("target:{target}"),
            Self::Many(class) => format!("many:{}", class.code()),
            Self::Source => "cause:source".to_owned(),
            Self::Login => "cause:login".to_owned(),
            Self::Replica => "cause:replica".to_owned(),
            Self::Disk => "cause:disk".to_owned(),
            Self::Quota => "cause:quota".to_owned(),
            Self::Address => "cause:address".to_owned(),
            Self::Collector => "cause:collector".to_owned(),
            Self::Vault => "cause:vault".to_owned(),
        }
    }

    /// The title and the message. `repository` is `owner/name` of the target.
    #[must_use]
    pub fn text(self, class: FailureClass, repository: Option<&str>) -> (String, String) {
        let (title, message) = match self {
            Self::Target(_) => {
                let repository = repository.unwrap_or("a repository");
                return (
                    format!("The backup of {repository} fails"),
                    reason(class).to_owned(),
                );
            }
            Self::Many(class) => {
                return (
                    "The backup of more repositories fails".to_owned(),
                    format!("They have the same problem. {}", reason(class)),
                );
            }
            Self::Source => (
                "Vault cannot read from GitHub",
                "GitHub did not answer several times in a row. The mirrors and the snapshots stay, \
                 and Vault tries again by itself.",
            ),
            Self::Login => (
                "GitHub asks Vault for a login",
                "At least one repository is private, and the token of Vault is missing or refused. \
                 Set a valid token and restart Vault.",
            ),
            Self::Replica => (
                "Vault cannot use its S3 storage",
                "The storage did not answer or refused several times in a row. The local snapshots \
                 stay, and Vault tries again by itself. Check the storage and its keys.",
            ),
            Self::Disk => (
                "The disk of Vault is full",
                "New backups stop until there is space. The finished ones stay.",
            ),
            Self::Quota => (
                "The storage limit of Vault is reached",
                "New data does not fit into the configured limit. The finished backups stay. Raise \
                 the limit or back up fewer repositories.",
            ),
            Self::Address => (
                "Vault does not know where the repositories are",
                "The backup policy names at least one repository without its owner and name.",
            ),
            Self::Collector => (
                "The backup policy asks for data that Vault does not collect",
                "The Git part of the backups goes on. Change the policy or configure the collector.",
            ),
            Self::Vault => (
                "Vault does not work as it should",
                "Some backup work failed several times in a row for an internal reason. The log of \
                 the service says more.",
            ),
        };
        (title.to_owned(), message.to_owned())
    }
}

impl FailureClass {
    /// How many failures in a row make this class news. A transient failure often ends by itself.
    #[must_use]
    pub const fn failures_before_alarm(self) -> u32 {
        match self {
            Self::DiskFull => 1,
            _ if matches!(self.group(), FailureGroup::Transient) => 3,
            _ => 1,
        }
    }
}

/// What happened to one repository, and what helps.
const fn reason(class: FailureClass) -> &'static str {
    match class {
        FailureClass::RepositoryUnavailable => {
            "GitHub does not show the repository any more: it is gone or private. The snapshots \
             that Vault has stay."
        }
        FailureClass::RepositoryTooLarge => {
            "It is larger than the limit for one repository. Raise the limit or exclude it."
        }
        FailureClass::UnsupportedSource => {
            "It is empty, or it has a form that Vault cannot preserve."
        }
        FailureClass::MirrorCorruption => {
            "The local mirror is damaged. The snapshots that passed their check stay."
        }
        FailureClass::OffsiteMismatch => {
            "The copy in the S3 storage differs from the local snapshot. The local one stays."
        }
        FailureClass::RestoreDrillFailed => {
            "The last restore drill could not bring the repository back from its snapshot."
        }
        FailureClass::ArtifactVerificationFailed | FailureClass::ManifestMismatch => {
            "A stored snapshot did not pass its check."
        }
        FailureClass::LfsIncomplete => "At least one LFS object is missing.",
        _ => "The log of Vault names the reason.",
    }
}

/// A notification could not be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the notification could not be built: {0}")]
pub struct NotificationError(String);

/// Builds the event that tells one user.
///
/// # Errors
///
/// [`NotificationError`] when a text or an identifier is not representable.
pub fn notification(
    user: Uuid,
    subject: AlarmSubject,
    class: FailureClass,
    repository: Option<&str>,
) -> Result<EventEnvelope, NotificationError> {
    let (title, message) = subject.text(class, repository);
    event(user, &title, &message)
}

/// Builds the event that tells one user that a repository has no commit of its earlier history, and
/// which snapshot and which pin keep that history.
///
/// # Errors
///
/// [`NotificationError`] when a text or an identifier is not representable.
pub fn replaced_history(
    user: Uuid,
    repository: Option<&str>,
    snapshot: Uuid,
    pin: Uuid,
) -> Result<EventEnvelope, NotificationError> {
    let repository = repository.unwrap_or("a repository");
    event(
        user,
        &format!("The history of {repository} was replaced"),
        &format!(
            "It has no commit in common with the history before: a forced push, or another \
             repository under the same name. Vault goes on with the new history and keeps the \
             snapshot {snapshot} of the old one until an operator releases it: \
             ratatoskr-vault unpin {pin}"
        ),
    )
}

fn event(user: Uuid, title: &str, message: &str) -> Result<EventEnvelope, NotificationError> {
    fn wrong(error: impl core::fmt::Display) -> NotificationError {
        NotificationError(error.to_string())
    }
    let (event_id, notification_id) = (Uuid::now_v7(), Uuid::now_v7());
    let recipient = TenantRef::parse(&format!("user:{user}")).map_err(wrong)?;
    let payload = NotificationRaised {
        notification_id: NotificationId(notification_id),
        class_registry_version: NOTIFICATION_CLASS_REGISTRY_VERSION,
        class: NotificationClass::BackupOutcome,
        recipient,
        title: SafeMessage::parse(title).map_err(wrong)?,
        message: Some(SafeMessage::parse(message).map_err(wrong)?),
        operation_ref: None,
        analysis_ref: None,
        priority_hint: None,
        quiet_hours: None,
        extensions: Extensions::new(),
    };
    let mut envelope = EventEnvelope {
        event_id: EventId(event_id),
        event_type: NotificationRaised::event_type(),
        occurred_at: WireTimestamp::now(),
        producer: ProducerName::parse("ratatoskr-vault").map_err(wrong)?,
        aggregate_id: EntityRef::parse(&format!("notification:{notification_id}"))
            .map_err(wrong)?,
        correlation_id: EntityRef::parse(&format!("event:{event_id}")).map_err(wrong)?,
        causation_id: None,
        tenant_id: Some(recipient),
        schema_version: EnvelopeSchemaVersion::CURRENT,
        payload: serde_json::Map::new(),
        extensions: Extensions::new(),
    };
    envelope.set_payload(&payload).map_err(wrong)?;
    Ok(envelope)
}
