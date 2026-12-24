//! Shared helpers for the runner integration tests.
//!
//! The probe executable (this crate's `tests/probe.rs`, compiled `harness = false`) stands in
//! for the trusted Git binary: `RunConfig.git_binary` is trusted configuration, so tests may
//! point it at the probe to observe exactly what a confined child would see and produce.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "assertions in a test binary"
)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ratatoskr_vault_gitrunner::{GitRunner, RunConfig, Subcommand};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A unique scratch directory that removes itself on drop.
pub(crate) struct TempRoot(PathBuf);

impl TempRoot {
    /// Creates the scratch root.
    pub(crate) fn new(label: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "vault-gitrunner-{label}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("scratch root must be created");
        Self(dir)
    }

    /// The scratch path.
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ignored = std::fs::remove_dir_all(&self.0);
    }
}

// Fixture builders are shared across test binaries; any single binary uses only part of the
// set, so the unused ones are expected, not accidental.
#[allow(dead_code)]
pub(crate) mod fixtures;

/// Locates the compiled probe executable next to this test binary.
///
/// Cargo writes each test binary of a package to `<package>/<hash>/out/<name>-<hash>`, so the probe
/// is in the `out` directory of a sibling unit; the newest one is the current build.
pub(crate) fn probe_exe() -> PathBuf {
    let self_exe = std::env::current_exe().expect("current test binary must be locatable");
    let units = self_exe
        .ancestors()
        .nth(3)
        .expect("test binary is inside a unit directory of its package");
    let entries = std::fs::read_dir(units)
        .expect("the package build directory must be readable")
        .flatten()
        .filter_map(|unit| std::fs::read_dir(unit.path().join("out")).ok())
        .flat_map(Iterator::flatten);
    let mut newest = None;
    for entry in entries {
        let path = entry.path();
        // Cargo writes `probe-<hash>` for the binary next to `probe-<hash>.d` dep-info files
        // and object files; only the extensionless regular file is executable.
        let is_extensionless_executable = entry.file_name().to_string_lossy().starts_with("probe-")
            && path.extension().is_none()
            && path.is_file();
        if is_extensionless_executable {
            let modified = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            if newest
                .as_ref()
                .is_none_or(|(newest_modified, _)| modified > *newest_modified)
            {
                newest = Some((modified, path));
            }
        }
    }
    if let Some((_modified, path)) = newest {
        return path;
    }
    panic!(
        "probe-<hash> executable not found under {}",
        units.display()
    );
}

/// Writes the probe instruction file into `dir`.
#[allow(dead_code, reason = "not every test binary drives the probe")]
pub(crate) fn instruct_probe(dir: &Path, instructions: &str) {
    std::fs::write(dir.join("probe-instructions"), instructions)
        .expect("probe instructions must be writable");
}

/// Builds a runner whose "Git" is the probe, executing in `working_directory`.
#[allow(dead_code, reason = "not every test binary drives the probe")]
pub(crate) fn probe_runner(
    working_directory: &Path,
    deadline: std::time::Duration,
    stdout_cap_bytes: usize,
    stderr_cap_bytes: usize,
) -> GitRunner {
    GitRunner::new(RunConfig {
        git_binary: probe_exe(),
        allowed: vec![Subcommand::Version],
        working_directory: working_directory.to_path_buf(),
        run_home: working_directory.join("home"),
        deadline,
        stdout_cap_bytes,
        stderr_cap_bytes,
        credential_helper: working_directory.join("no-helper"),
    })
}

/// Builds a probe runner that may fetch, for assertions about source-dependent settings.
#[allow(dead_code, reason = "not every test binary drives the probe")]
pub(crate) fn fetch_probe_runner(working_directory: &Path) -> GitRunner {
    GitRunner::new(RunConfig {
        git_binary: probe_exe(),
        allowed: vec![Subcommand::Fetch],
        working_directory: working_directory.to_path_buf(),
        run_home: working_directory.join("home"),
        deadline: std::time::Duration::from_secs(10),
        stdout_cap_bytes: 256 * 1024,
        stderr_cap_bytes: 128 * 1024,
        credential_helper: working_directory.join("no-helper"),
    })
}
