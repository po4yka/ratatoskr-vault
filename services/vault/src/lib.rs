//! The `ratatoskr-vault` service library: the reconciliation cycle and the worker the deployable
//! runs.
//!
//! Kept separate from the binary so integration tests drive the real cycle end to end.

mod history;
pub mod lfs_collection;
pub mod mirror_lifecycle;
pub mod operator;
pub mod policy_bus;
pub mod read_api;
pub mod reconcile;
pub mod replication;
pub mod restore_verification;
pub mod retention;
mod run_dir;
pub mod snapshot_lifecycle;
#[cfg(feature = "test-support")]
pub mod test_support;
pub mod wiki;
pub mod worker;
