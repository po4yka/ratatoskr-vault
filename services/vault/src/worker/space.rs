//! The space that is really left on the disk. The budgets of Vault know nothing about the other
//! users of the disk, so a clone and a new snapshot look at the disk too.

use std::path::Path;

use ratatoskr_vault_core::error::FailureClass;

use super::{JobFailure, Share, Worker};

impl Worker {
    /// The bytes that Vault may still write under every one of these paths.
    pub(super) fn free_disk(&self, paths: &[&Path]) -> Result<u64, JobFailure> {
        let mut least = u64::MAX;
        for path in paths {
            let disk = nix::sys::statvfs::statvfs(*path).map_err(|error| {
                tracing::warn!(%error, "the free space of the disk could not be read");
                FailureClass::DependencyUnavailable
            })?;
            let free = disk.blocks_available().saturating_mul(disk.fragment_size());
            least = least.min(free);
        }
        Ok(least.saturating_sub(self.settings.mirror.min_free_bytes))
    }

    /// The room for a new bundle, which is on the disk twice until it is published.
    pub(super) fn take_snapshot_disk(&self, bundle_bytes: u64) -> Result<Share<'_>, JobFailure> {
        let needed = bundle_bytes.saturating_mul(2);
        let free = self.free_disk(&[
            &self.settings.snapshots.root,
            &self.settings.mirror.work_root,
        ])?;
        if needed >= free {
            return Err(FailureClass::DiskFull.into());
        }
        self.snapshot_disk.take(needed, free)
    }
}
