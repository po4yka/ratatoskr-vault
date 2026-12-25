//! The error taxonomy of Vault: which part failed, and how a backup failure is classified.
//!
//! Two closed sets live here. [`Subsystem`] names the part of the process; it is telemetry
//! vocabulary with bounded cardinality and never reaches a client. [`FailureClass`] classifies a
//! backup-domain failure along the three groups `AGENTS.md` defines — transient, action-required,
//! integrity — so callers decide between retrying, alerting a human, and refusing to report
//! healthy. Integrity failures are structurally non-retryable-to-success: no amount of retrying
//! makes corrupt bytes verify.
//!
//! There is deliberately no client-facing fault envelope here. Vault serves an admin plane whose
//! bodies carry closed-vocabulary check states; the public API surface arrives at a later plan
//! item together with the wire contracts it must speak.

/// Which part of the process failed.
///
/// Bounded-cardinality telemetry only: never on a wire, never in a response body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Subsystem {
    /// Reading or validating the typed configuration.
    Config,
    /// The subscriber, the exporter or an instrument.
    Telemetry,
    /// The HTTP harness: a listener, a middleware, or a handler.
    Http,
    /// The database pool, the schema, or a query.
    Persistence,
}

impl Subsystem {
    /// Every subsystem, so the label set can never grow silently. The array length is the
    /// documented count, so adding a variant without updating it does not compile.
    pub const ALL: [Self; 4] = [Self::Config, Self::Telemetry, Self::Http, Self::Persistence];

    /// The telemetry label and log field value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Telemetry => "telemetry",
            Self::Http => "http",
            Self::Persistence => "persistence",
        }
    }
}

impl core::fmt::Display for Subsystem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How long a backup failure may be kept from a human.
///
/// The three groups `AGENTS.md` defines in "Failure handling". A group, not a boolean: the answer
/// to "what does the operator do about this" has exactly three shapes — wait, act, investigate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FailureGroup {
    /// Repeating the operation later can succeed without anybody changing anything.
    Transient,
    /// Somebody must change a credential, a quota, a policy, or the repository itself.
    ActionRequired,
    /// Stored bytes do not match their evidence. Never reported as healthy, whatever happens
    /// next (`docs/ARCHITECTURE.md` section 26, invariant 14).
    Integrity,
}

impl FailureGroup {
    /// Whether retrying the identical operation is a reasonable first response.
    #[must_use]
    pub const fn retryable(self) -> bool {
        matches!(self, Self::Transient)
    }
}

/// The closed classification of one backup-domain failure.
///
/// Every variant fixes a stable code and a group. Nothing here is derived from data, so a hostile
/// repository name or a provider message cannot mint a new class. Variants arrive as the features
/// that produce them; the set below is what `AGENTS.md` names today.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FailureClass {
    // ---- Transient ----
    /// The network, the Git host or the object store did not answer.
    RemoteUnavailable,
    /// The provider asked us to slow down.
    RateLimited,
    /// The local disk has no space left.
    DiskFull,
    /// A dependency this process needs (database, bus, storage backend) refused work.
    DependencyUnavailable,
    /// The process was interrupted mid-operation; state is diagnosable and resumable.
    Interrupted,

    // ---- Action required ----
    /// A credential was revoked, expired, or lacks the scope this operation needs.
    AuthRequired,
    /// The repository is gone, renamed beyond recognition, or inaccessible to the credential.
    RepositoryUnavailable,
    /// The storage that all targets share is spent; continuing would exhaust the host.
    QuotaExceeded,
    /// The repository or one of its files is larger than one repository may be.
    RepositoryTooLarge,
    /// The repository uses a configuration this policy does not preserve (an unsupported filter,
    /// an unsafe submodule).
    UnsupportedSource,
    /// No delivery named the owner and the name of the repository, so there is no address to clone.
    SourceUnknown,
    /// The policy asks for provider data that no approved collector preserves.
    CollectorUnsupported,

    // ---- Integrity ----
    /// `git fsck` found the mirror's object database damaged.
    MirrorCorruption,
    /// An artifact failed format verification (`git bundle verify`) or hash comparison.
    ArtifactVerificationFailed,
    /// The stored manifest does not match the artifact it describes.
    ManifestMismatch,
    /// Policy requires LFS and objects are missing; preserving pointers alone is not preservation.
    LfsIncomplete,
    /// The off-host copy differs from the local artifact after transfer.
    OffsiteMismatch,
    /// A restore drill could not reconstruct a usable repository from the artifact.
    RestoreDrillFailed,
    /// A path escaped, or tried to escape, its configured root.
    UnsafePath,
}

impl FailureClass {
    /// Every class, grouped transient-first. The array length is the documented count, so adding
    /// a variant without updating it does not compile.
    pub const ALL: [Self; 19] = [
        Self::RemoteUnavailable,
        Self::RateLimited,
        Self::DiskFull,
        Self::DependencyUnavailable,
        Self::Interrupted,
        Self::AuthRequired,
        Self::RepositoryUnavailable,
        Self::QuotaExceeded,
        Self::RepositoryTooLarge,
        Self::UnsupportedSource,
        Self::SourceUnknown,
        Self::CollectorUnsupported,
        Self::MirrorCorruption,
        Self::ArtifactVerificationFailed,
        Self::ManifestMismatch,
        Self::LfsIncomplete,
        Self::OffsiteMismatch,
        Self::RestoreDrillFailed,
        Self::UnsafePath,
    ];

    /// The class of a stored code, or nothing for a code that no class has.
    #[must_use]
    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|class| class.code() == code)
    }

    /// How long to wait after the `failures`-th failure in a row, counted from 1.
    ///
    /// A transient failure starts at 1 minute and doubles up to 6 hours. Any other failure waits a
    /// day: no retry repairs it, and a daily look finds out that somebody did.
    #[must_use]
    pub fn retry_delay(self, failures: u32) -> std::time::Duration {
        if !self.group().retryable() {
            return std::time::Duration::from_hours(24);
        }
        let doublings = failures.saturating_sub(1).min(9);
        std::time::Duration::from_mins(1_u64 << doublings).min(std::time::Duration::from_hours(6))
    }

    /// The stable, machine-actionable code — the only member a consumer may branch on.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::RemoteUnavailable => "vault.remote.unavailable",
            Self::RateLimited => "vault.remote.rate_limited",
            Self::DiskFull => "vault.storage.disk_full",
            Self::DependencyUnavailable => "vault.dependency.unavailable",
            Self::Interrupted => "vault.operation.interrupted",
            Self::AuthRequired => "vault.auth.required",
            Self::RepositoryUnavailable => "vault.repository.unavailable",
            Self::QuotaExceeded => "vault.storage.quota_exceeded",
            Self::RepositoryTooLarge => "vault.repository.too_large",
            Self::UnsupportedSource => "vault.source.unsupported",
            Self::SourceUnknown => "vault.source.unknown",
            Self::CollectorUnsupported => "vault.collector.unsupported",
            Self::MirrorCorruption => "vault.mirror.corrupt",
            Self::ArtifactVerificationFailed => "vault.artifact.verification_failed",
            Self::ManifestMismatch => "vault.manifest.mismatch",
            Self::LfsIncomplete => "vault.lfs.incomplete",
            Self::OffsiteMismatch => "vault.offsite.mismatch",
            Self::RestoreDrillFailed => "vault.restore.drill_failed",
            Self::UnsafePath => "vault.path.unsafe",
        }
    }

    /// The group the class belongs to. Exhaustive over [`FailureClass::ALL`] by construction: a
    /// new variant does not compile until it has chosen one, and choosing wrong is a reviewed
    /// diff away from choosing right.
    #[must_use]
    pub const fn group(self) -> FailureGroup {
        match self {
            Self::RemoteUnavailable
            | Self::RateLimited
            | Self::DiskFull
            | Self::DependencyUnavailable
            | Self::Interrupted => FailureGroup::Transient,
            Self::AuthRequired
            | Self::RepositoryUnavailable
            | Self::QuotaExceeded
            | Self::RepositoryTooLarge
            | Self::UnsupportedSource
            | Self::SourceUnknown
            | Self::CollectorUnsupported => FailureGroup::ActionRequired,
            Self::MirrorCorruption
            | Self::ArtifactVerificationFailed
            | Self::ManifestMismatch
            | Self::LfsIncomplete
            | Self::OffsiteMismatch
            | Self::RestoreDrillFailed
            | Self::UnsafePath => FailureGroup::Integrity,
        }
    }
}

impl core::fmt::Display for FailureClass {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.code())
    }
}

/// The typed error set of Vault's store operations (design D8).
///
/// Variants arrive with the features that raise them and are never derived from untrusted data:
/// a hostile repository name cannot mint a new variant. Domain refusals name their inputs so
/// callers can distinguish expected conflicts from bugs; [`VaultError::StorageFailed`] keeps
/// infrastructure detail on the telemetry channel instead of inside the value.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum VaultError {
    /// A delivered desired-state record failed validation; the named input was refused.
    InvalidDelivery {
        /// The rejected field, using the stable delivery-field vocabulary.
        field: &'static str,
    },
    /// A target move the database guard refused: the machine does not allow it.
    IllegalTransition {
        /// The status the target had before the refused move.
        from: String,
        /// The status the refused move asked for.
        to: String,
    },
    /// A delivery whose `(source, message_id)` pair was already consumed: at-least-once
    /// transport redelivers, the inbox dedups, and the replay is refused without side effects.
    DuplicateDelivery,
    /// An infrastructure failure underneath a store operation: pool, connection, or query
    /// failure no domain rule names. Details stay on the telemetry channel, never here.
    StorageFailed,
}
