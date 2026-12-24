//! The desired-state delivery boundary: raw records enter, validated records leave.
//!
//! Vault defines its own input contract (design D1): importing catalog types would couple this
//! crate to star/list models the bounded-context rules forbid. Deliveries arrive shaped like
//! messages, are validated once, and only the validated form may drive planning or persistence.
//! The live producer is the policy lane: [`crate::policy_feed`] maps GitHub's desired backup
//! policy document to these deliveries, and the service feeds them through the reconciliation
//! cycle (XR-021 CONTRACTS.md section S09).

use uuid::Uuid;

use crate::error::VaultError;

/// One delivered desired-state message, exactly as the transport handed it over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingDelivery {
    /// The provider owning the repository (`github`).
    pub provider: String,
    /// The provider-side opaque repository id.
    pub external_repository_id: String,
    /// The dedup source label of the transport lane.
    pub source: String,
    /// The transport message id; the `(source, message_id)` pair dedups at the inbox.
    pub message_id: Uuid,
    /// The raw desired-state record, validated inside the cycle.
    pub delivery: DesiredStateDelivery,
}

/// The namespace the correlation key of a non-UUID identifier is derived in.
const CORRELATION_NAMESPACE: Uuid = Uuid::from_u128(0x7261_7461_746f_736b_7200_7661_756c_7401);

/// The UUID that keys retention evidence for a delivery's correlation identifier.
///
/// Evidence tables key their rows by UUID, while the contract's correlation identifier is text
/// (`backup_policy:<version>` from the policy lane). A UUID identifier is its own key; any other
/// text maps to a stable `UUIDv5` of itself, so evidence stays linkable to the revision text.
#[must_use]
pub fn correlation_key(correlation_id: &str) -> Uuid {
    Uuid::parse_str(correlation_id)
        .unwrap_or_else(|_| Uuid::new_v5(&CORRELATION_NAMESPACE, correlation_id.as_bytes()))
}

/// Where a repository is, in the words of its provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositorySource {
    /// The account that owns the repository.
    pub owner: String,
    /// The name of the repository.
    pub name: String,
}

impl RepositorySource {
    /// The address of the repository below `base`, such as `https://github.com`.
    #[must_use]
    pub fn url(&self, base: &str) -> String {
        format!("{base}/{}/{}.git", self.owner, self.name)
    }

    /// Both words go into a URL, so only the characters that the contract allows pass.
    fn is_valid(&self) -> bool {
        let clean = |word: &str, longest: usize, extra: &[char]| {
            (1..=longest).contains(&word.len())
                && word
                    .chars()
                    .all(|letter| letter.is_ascii_alphanumeric() || extra.contains(&letter))
        };
        clean(&self.owner, 39, &['-', '_'])
            && !self.owner.starts_with(['-', '_'])
            && clean(&self.name, 100, &['-', '_', '.'])
            && !matches!(self.name.as_str(), "." | "..")
    }
}

/// How often a mirror is refreshed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Cadence {
    /// On every change. Vault hears of no change, so it looks every hour.
    Eager,
    /// Once a day.
    #[default]
    Daily,
    /// Once a week.
    Weekly,
}

impl Cadence {
    /// The stored word.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Eager => "eager",
            Self::Daily => "daily",
            Self::Weekly => "weekly",
        }
    }

    /// Reads the stored word.
    #[must_use]
    pub fn from_word(word: &str) -> Option<Self> {
        [Self::Eager, Self::Daily, Self::Weekly]
            .into_iter()
            .find(|cadence| cadence.as_str() == word)
    }

    /// The time from one successful fetch to the next one.
    #[must_use]
    pub const fn interval(self) -> std::time::Duration {
        match self {
            Self::Eager => std::time::Duration::from_hours(1),
            Self::Daily => std::time::Duration::from_hours(24),
            Self::Weekly => std::time::Duration::from_hours(24 * 7),
        }
    }
}

/// What a delivery says about the repository itself, apart from the wanted preservation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RepositoryFacts {
    /// Absent while the producer does not name the repository. Vault then cannot clone it.
    pub source: Option<RepositorySource>,
    /// The refresh cadence.
    pub cadence: Cadence,
    /// The size that the producer expects, in bytes.
    pub size_hint_bytes: Option<u64>,
    /// The users in whose catalog the repository is. Personal data: it is in no log, no event and
    /// no metric.
    pub user_ids: Vec<Uuid>,
}

/// A desired-state record exactly as delivered, before any validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesiredStateDelivery {
    /// Preservation level exactly as delivered; must name one of the five policy levels.
    pub preservation_level: String,
    /// Whether the target resists automatic exclusion; absent means the delivery omitted it.
    pub pinned: Option<bool>,
    /// Whether the wiki repository is included; absent means the delivery omitted it.
    pub include_wiki: Option<bool>,
    /// Whether releases and their assets are included; absent means the delivery omitted it.
    pub include_releases: Option<bool>,
    /// Whether issues and comments are included; absent means the delivery omitted it.
    pub include_issues: Option<bool>,
    /// Identifier correlating this delivery with its origin request.
    pub correlation_id: String,
    /// Monotonic per-target revision; an absent revision cannot be ordered against stored state.
    pub policy_revision: Option<u64>,
    /// Where the repository is and how often it is fetched.
    pub repository: RepositoryFacts,
}

/// The validated form of a delivery; only this may drive planning and persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedDelivery {
    /// Preservation level exactly as delivered.
    pub preservation_level: String,
    /// Whether the target resists automatic exclusion.
    pub pinned: Option<bool>,
    /// Whether the wiki repository is included.
    pub include_wiki: Option<bool>,
    /// Whether releases and their assets are included.
    pub include_releases: Option<bool>,
    /// Whether issues and comments are included.
    pub include_issues: Option<bool>,
    /// Identifier correlating this delivery with its origin request.
    pub correlation_id: String,
    /// Monotonic per-target revision.
    pub policy_revision: Option<u64>,
    /// Where the repository is and how often it is fetched.
    pub repository: RepositoryFacts,
}

/// Validates a delivered desired-state record against the input contract.
///
/// A refusal names the rejected field: an unknown `preservation_level`, a missing
/// `policy_revision`, or a blank `correlation_id` each yield [`VaultError::InvalidDelivery`].
///
/// # Errors
///
/// Returns [`VaultError::InvalidDelivery`] naming the first rejected field, in contract order:
/// `preservation_level`, then `policy_revision`, then `correlation_id`, then `repository_source`.
///
/// The optional inclusion flags pass through unresolved; resolving their defaults is a concern
/// of the stage that consumes the validated record, not of validity itself.
pub fn validate_delivery(delivery: &DesiredStateDelivery) -> Result<ValidatedDelivery, VaultError> {
    const PRESERVATION_LEVELS: [&str; 5] = [
        "none",
        "metadata_only",
        "git_mirror",
        "git_mirror_with_lfs",
        "complete_archive",
    ];

    if !PRESERVATION_LEVELS.contains(&delivery.preservation_level.as_str()) {
        return Err(VaultError::InvalidDelivery {
            field: "preservation_level",
        });
    }
    if delivery.policy_revision.is_none() {
        return Err(VaultError::InvalidDelivery {
            field: "policy_revision",
        });
    }
    if delivery.correlation_id.is_empty() {
        return Err(VaultError::InvalidDelivery {
            field: "correlation_id",
        });
    }

    if delivery
        .repository
        .source
        .as_ref()
        .is_some_and(|source| !source.is_valid())
    {
        return Err(VaultError::InvalidDelivery {
            field: "repository_source",
        });
    }

    Ok(ValidatedDelivery {
        preservation_level: delivery.preservation_level.clone(),
        pinned: delivery.pinned,
        include_wiki: delivery.include_wiki,
        include_releases: delivery.include_releases,
        include_issues: delivery.include_issues,
        correlation_id: delivery.correlation_id.clone(),
        policy_revision: delivery.policy_revision,
        repository: delivery.repository.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_delivery() -> DesiredStateDelivery {
        DesiredStateDelivery {
            preservation_level: "git_mirror".to_owned(),
            pinned: Some(false),
            include_wiki: Some(false),
            include_releases: Some(true),
            include_issues: Some(true),
            correlation_id: "corr-1".to_owned(),
            policy_revision: Some(7),
            repository: RepositoryFacts::default(),
        }
    }

    fn source(owner: &str, name: &str) -> RepositorySource {
        RepositorySource {
            owner: owner.to_owned(),
            name: name.to_owned(),
        }
    }

    #[test]
    fn a_repository_name_cannot_change_the_address() {
        for (owner, name, accepted) in [
            ("po4yka", "ratatoskr-vault", true),
            ("po4yka", ".github", true),
            ("po4yka", "a.b_c-1", true),
            ("po4yka", "..", false),
            ("po4yka", "", false),
            ("po4yka", "a/b", false),
            ("po4yka", "a?b", false),
            ("user@evil.example", "a", false),
            ("..", "a", false),
            ("-o", "a", false),
        ] {
            let mut delivery = valid_delivery();
            delivery.repository.source = Some(source(owner, name));
            assert_eq!(
                validate_delivery(&delivery).is_ok(),
                accepted,
                "{owner}/{name}"
            );
        }
        assert_eq!(
            source("po4yka", "ratatoskr-vault").url("https://github.com"),
            "https://github.com/po4yka/ratatoskr-vault.git"
        );
    }

    #[test]
    fn malformed_deliveries_are_rejected() {
        let mut unknown_level = valid_delivery();
        unknown_level.preservation_level = "starred".to_owned();

        let mut missing_revision = valid_delivery();
        missing_revision.policy_revision = None;

        let mut blank_correlation = valid_delivery();
        blank_correlation.correlation_id = String::new();

        assert_eq!(
            validate_delivery(&unknown_level),
            Err(VaultError::InvalidDelivery {
                field: "preservation_level"
            })
        );
        assert_eq!(
            validate_delivery(&missing_revision),
            Err(VaultError::InvalidDelivery {
                field: "policy_revision"
            })
        );
        assert_eq!(
            validate_delivery(&blank_correlation),
            Err(VaultError::InvalidDelivery {
                field: "correlation_id"
            })
        );
    }
}
