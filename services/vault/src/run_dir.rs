//! The directory of one run. It goes away with the run, also when the run is cancelled.

use std::path::PathBuf;

/// Removes the directory when it is dropped. A process that dies leaves it; the worker removes
/// what a dead process left before it starts work.
#[derive(Debug)]
pub(crate) struct RunDir(pub(crate) PathBuf);

impl Drop for RunDir {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "the directory of a finished run could not be removed");
        }
    }
}
