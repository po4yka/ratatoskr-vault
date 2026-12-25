//! Which first commits the source leads to. Two histories with a common commit have a common first
//! commit, so without a common one the source replaced its whole history.

use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::Path;

use ratatoskr_vault_gitrunner::{GitOperation, REF_LIST_CAP_BYTES};

use crate::snapshot_lifecycle::{SnapshotFailure, SnapshotLifecycle, require_success};

/// More first commits than this are not compared.
const MOST_FIRST_COMMITS: usize = 100_000;

impl SnapshotLifecycle {
    /// The commits without a parent behind the refs that the source had at the last fetch.
    ///
    /// The mirror also keeps refs that the source deleted, and those would hide a replacement. Git
    /// lists what the source really has in `FETCH_HEAD`. After a clone there is none, and then the
    /// refs of the mirror are those of the source.
    ///
    /// # Errors
    ///
    /// Returns a failure when Git cannot read the history, or when it has too many first commits.
    pub async fn first_commits(&self, mirror: &Path) -> Result<Vec<String>, SnapshotFailure> {
        let objects: BTreeSet<String> = match std::fs::File::open(mirror.join("FETCH_HEAD")) {
            Ok(file) => {
                let mut bytes = Vec::new();
                let most = REF_LIST_CAP_BYTES as u64;
                file.take(most).read_to_end(&mut bytes)?;
                if bytes.len() == REF_LIST_CAP_BYTES {
                    return Err("too many fetched refs".into());
                }
                // The rest of a line holds the name of a ref and need not be UTF-8.
                bytes
                    .split(|byte| *byte == b'\n')
                    .filter(|line| !line.is_empty())
                    .map(|line| {
                        let id = line.split(|byte| *byte == b'\t').next().unwrap_or_default();
                        String::from_utf8_lossy(id).into_owned()
                    })
                    .collect()
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => self
                .mirror_refs(mirror)
                .await?
                .into_iter()
                .map(|found| found.oid)
                .collect(),
            Err(error) => return Err(error.into()),
        };
        if objects.is_empty() {
            return Ok(Vec::new());
        }
        let operation = GitOperation::first_commits(objects.iter().map(String::as_str))
            .ok_or("malformed object id")?;
        let bytes = crate::mirror_lifecycle::directory_size(mirror)?;
        let listed = self
            .runner(mirror.to_path_buf(), &self.home(), bytes)
            .run(&operation)
            .await
            .map_err(|error| error.to_string())?;
        require_success(&listed, "the first commits could not be listed")?;
        let text = String::from_utf8_lossy(&listed.stdout);
        let commits: Vec<String> = text.lines().map(str::to_owned).collect();
        if commits.len() > MOST_FIRST_COMMITS {
            return Err("too many first commits".into());
        }
        Ok(commits)
    }
}
