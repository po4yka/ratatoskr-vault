//! Wiki sibling discovery followed by the ordinary independently quota-admitted mirror lifecycle.

use ratatoskr_vault_core::error::{FailureClass, VaultError};
use ratatoskr_vault_gitrunner::{Credentials, GitRunner, SourceUrl, WikiProbeResult};
use ratatoskr_vault_persistence::{Database, WikiDiscovery};
use uuid::Uuid;

use crate::mirror_lifecycle::{LifecycleOutcome, MirrorLifecycle, MirrorRequest};

/// Terminal result of one policy-authorized wiki discovery pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WikiMirrorOutcome {
    /// The provider confirmed that the sibling does not exist.
    Absent,
    /// Discovery failed closed and no target was enrolled.
    Failed,
    /// The sibling was enrolled and passed through the shared mirror lifecycle.
    Mirrored {
        /// Stable sibling target identity.
        child_target_id: Uuid,
        /// Independent mirror result and evidence.
        lifecycle: LifecycleOutcome,
    },
}

/// Result of one search for a wiki.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Discovered {
    /// The wiki exists and is a target now.
    Present {
        /// The target of the wiki.
        child_target_id: Uuid,
        /// Its address.
        source: String,
    },
    /// There is no wiki.
    Absent,
    /// The search gave no answer.
    Failed(FailureClass),
}

/// Coordinates a typed no-checkout probe with durable sibling enrollment and shared mirroring.
#[derive(Debug, Clone)]
pub struct WikiCoordinator {
    database: Database,
    probe_runner: GitRunner,
    lifecycle: MirrorLifecycle,
}

impl WikiCoordinator {
    /// Creates a coordinator from already bounded execution components.
    #[must_use]
    pub const fn new(
        database: Database,
        probe_runner: GitRunner,
        lifecycle: MirrorLifecycle,
    ) -> Self {
        Self {
            database,
            probe_runner,
            lifecycle,
        }
    }

    /// Discovers and, when present, mirrors the wiki as a sibling target.
    ///
    /// The caller invokes this only after successful parent access and explicit wiki policy.
    /// Ambiguous, authentication, timeout, and transport failures are never treated as absence.
    ///
    /// # Errors
    ///
    /// Returns invalid delivery for an unsafe source or storage failure when terminal evidence
    /// cannot commit.
    pub async fn discover_and_mirror(
        &self,
        parent_target_id: Uuid,
        parent_source: &str,
        reservation_bytes: u64,
    ) -> Result<WikiMirrorOutcome, VaultError> {
        let discovered = self.discover(parent_target_id, parent_source, None).await?;
        let Discovered::Present {
            child_target_id,
            source,
        } = discovered
        else {
            return Ok(match discovered {
                Discovered::Absent => WikiMirrorOutcome::Absent,
                _ => WikiMirrorOutcome::Failed,
            });
        };
        let lifecycle = self
            .lifecycle
            .run(MirrorRequest::new(
                child_target_id,
                source,
                reservation_bytes,
            ))
            .await?;
        Ok(WikiMirrorOutcome::Mirrored {
            child_target_id,
            lifecycle,
        })
    }

    /// Looks for the wiki and enrolls it as a target of its own, without cloning it.
    ///
    /// `credentials` are those that reached the parent. A host asks a caller without a credential
    /// to log in when a repository does not exist. The wiki of a public repository is public, so
    /// that question means that there is no wiki.
    ///
    /// # Errors
    ///
    /// Returns invalid delivery for an unsafe source or storage failure when terminal evidence
    /// cannot commit.
    pub async fn discover(
        &self,
        parent_target_id: Uuid,
        parent_source: &str,
        credentials: Option<Credentials>,
    ) -> Result<Discovered, VaultError> {
        let unsafe_source = |_| VaultError::InvalidDelivery {
            field: "source_url",
        };
        let parent = SourceUrl::parse(parent_source).map_err(unsafe_source)?;
        let public = credentials.is_none();
        match self
            .probe_runner
            .probe_wiki(&parent, true, credentials)
            .await
        {
            WikiProbeResult::Present { .. } => {
                let sibling = parent.wiki_sibling().map_err(unsafe_source)?;
                let record = self
                    .database
                    .record_wiki_discovery(parent_target_id, WikiDiscovery::Present)
                    .await?;
                Ok(Discovered::Present {
                    child_target_id: record.child_target_id.ok_or(VaultError::StorageFailed)?,
                    source: sibling.as_str().to_owned(),
                })
            }
            WikiProbeResult::Absent => self.absent(parent_target_id).await,
            WikiProbeResult::AuthenticationFailed { .. } if public => {
                self.absent(parent_target_id).await
            }
            WikiProbeResult::AuthenticationFailed { .. } => {
                self.failed(parent_target_id, FailureClass::AuthRequired)
                    .await
            }
            WikiProbeResult::TimedOut | WikiProbeResult::OtherFailure { .. } => {
                self.failed(parent_target_id, FailureClass::RemoteUnavailable)
                    .await
            }
        }
    }

    async fn absent(&self, parent_target_id: Uuid) -> Result<Discovered, VaultError> {
        self.database
            .record_wiki_discovery(parent_target_id, WikiDiscovery::Absent)
            .await?;
        Ok(Discovered::Absent)
    }

    async fn failed(
        &self,
        parent_target_id: Uuid,
        class: FailureClass,
    ) -> Result<Discovered, VaultError> {
        self.database
            .record_wiki_discovery(
                parent_target_id,
                WikiDiscovery::Failed {
                    failure_class: class.code().to_owned(),
                },
            )
            .await?;
        Ok(Discovered::Failed(class))
    }
}
