//! Bounded capture of a finished Git process.
//!
//! A run outcome is the only evidence that leaves this crate: exit status plus whatever the
//! per-stream caps retained. Later sections extend it with truncation flags, duration, and
//! redaction; the type exists from the start so callers never see raw process handles.

/// Which standard stream a bound refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
}

impl core::fmt::Display for Stream {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Stdout => f.write_str("stdout"),
            Self::Stderr => f.write_str("stderr"),
        }
    }
}

/// The placeholder substituted for every occurrence of active secret material.
pub const REDACTED: &[u8] = b"[redacted]";

/// Replaces every occurrence of every `secrets` byte string in `bytes` with [`REDACTED`].
///
/// Applied to both captured streams before a result leaves the runner, so a chatty child cannot
/// echo credential material into logs or manifests.
#[must_use]
pub fn redact_secrets(mut bytes: Vec<u8>, secrets: &[Vec<u8>]) -> Vec<u8> {
    for secret in secrets {
        if secret.is_empty() || bytes.len() < secret.len() {
            continue;
        }
        let mut replaced = Vec::with_capacity(bytes.len());
        let mut rest = bytes.as_slice();
        while let Some(position) = rest
            .windows(secret.len())
            .position(|w| w == secret.as_slice())
        {
            let (head, tail) = rest.split_at(position);
            replaced.extend_from_slice(head);
            replaced.extend_from_slice(REDACTED);
            let (_, remainder) = tail.split_at(secret.len());
            rest = remainder;
        }
        replaced.extend_from_slice(rest);
        bytes = replaced;
    }
    bytes
}

/// The first `max_bytes` of `captured` as UTF-8, lossy and cut at a char boundary.
///
/// Typed failures carry a bounded excerpt so diagnostics survive without shipping megabytes of
/// tool output into an error variant.
#[must_use]
pub fn bounded_excerpt(captured: &[u8], max_bytes: usize) -> String {
    let end = captured.len().min(max_bytes);
    let longest_valid = (0..=end)
        .rev()
        .find(|cut| std::str::from_utf8(captured.get(..*cut).unwrap_or(&[])).is_ok());
    match longest_valid {
        Some(cut) if cut > 0 => {
            String::from_utf8_lossy(captured.get(..cut).unwrap_or(&[])).into_owned()
        }
        _ => String::from_utf8_lossy(captured.get(..end).unwrap_or(&[])).into_owned(),
    }
}

/// What one Git invocation produced.
#[derive(Debug, Clone)]
pub struct RunOutcome {
    /// The child's exit code, when it exited normally (`-1` when killed by a signal).
    pub exit_code: i32,
    /// Captured standard output, as retained under the configured cap.
    pub stdout: Vec<u8>,
    /// Captured standard error, as retained under the configured cap.
    pub stderr: Vec<u8>,
    /// True when standard output hit the cap and bytes were dropped.
    pub stdout_truncated: bool,
    /// True when standard error hit the cap and bytes were dropped.
    pub stderr_truncated: bool,
    /// How long the invocation took from spawn to completion or kill.
    pub duration: std::time::Duration,
}

/// Why a remote operation that exited with a failure did not work, from Git's own diagnostics.
///
/// A closed class only: the text itself names the repository and never leaves this crate through
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteFailure {
    /// The host wants a credential, or refuses the one it got.
    AuthenticationRequired,
    /// The host says that the repository does not exist for this caller.
    NotFound,
    /// The host asks for fewer requests.
    RateLimited,
    /// The local disk is full.
    DiskFull,
    /// A ref that the source deleted blocks the name of a new one, like `a` and `a/b`.
    RefsBlocked,
    /// Everything else: the network, the host, or a message this version does not know.
    Unavailable,
}

impl RunOutcome {
    /// Classifies the diagnostics of a failed clone, fetch or listing.
    #[must_use]
    pub fn remote_failure(&self) -> RemoteFailure {
        let text = String::from_utf8_lossy(&self.stderr).to_ascii_lowercase();
        let says = |phrases: &[&str]| phrases.iter().any(|phrase| text.contains(phrase));
        if says(&["no space left on device", "disk quota exceeded"]) {
            RemoteFailure::DiskFull
        } else if says(&["error: 429", "too many requests", "rate limit"]) {
            RemoteFailure::RateLimited
        } else if says(&[
            "repository not found",
            "does not appear to be a git repository",
            "error: 404",
            "' not found",
            "' does not exist",
        ]) {
            RemoteFailure::NotFound
        } else if says(&[
            "authentication failed",
            "could not read username",
            "could not read password",
            "invalid credentials",
            "access denied",
            "error: 401",
            "error: 403",
        ]) {
            RemoteFailure::AuthenticationRequired
        } else if says(&["; cannot create 'refs/", "old, conflicting branches"]) {
            RemoteFailure::RefsBlocked
        } else {
            RemoteFailure::Unavailable
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{RemoteFailure, RunOutcome};

    fn failed_with(stderr: &str) -> RunOutcome {
        RunOutcome {
            exit_code: 128,
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
            stdout_truncated: false,
            stderr_truncated: false,
            duration: std::time::Duration::ZERO,
        }
    }

    #[test]
    fn the_words_of_git_give_a_closed_class() {
        for (stderr, expected) in [
            (
                "fatal: could not read Username for 'https://github.com': terminal prompts disabled",
                RemoteFailure::AuthenticationRequired,
            ),
            (
                "remote: Invalid username or token.\nfatal: Authentication failed for 'https://github.com/a/b.git/'",
                RemoteFailure::AuthenticationRequired,
            ),
            (
                "remote: Repository not found.\nfatal: repository 'https://github.com/a/b.git/' not found",
                RemoteFailure::NotFound,
            ),
            (
                "fatal: '/srv/a.git' does not appear to be a git repository",
                RemoteFailure::NotFound,
            ),
            (
                "fatal: unable to access 'https://github.com/a/b.git/': The requested URL returned error: 429",
                RemoteFailure::RateLimited,
            ),
            (
                "error: cannot lock ref 'refs/heads/a/b': 'refs/heads/a' exists; cannot create 'refs/heads/a/b'\n ! [new branch]      a/b        -> a/b  (unable to update local ref)",
                RemoteFailure::RefsBlocked,
            ),
            // Git 2.56 updates all refs in one batch and says it in other words.
            (
                "error: some local refs could not be updated; try running\n 'git remote prune https://github.com/a/b.git' to remove any old, conflicting branches\n ! [new branch]      a/b        -> a/b  (unable to update local ref)",
                RemoteFailure::RefsBlocked,
            ),
            (
                "error: cannot lock ref 'refs/heads/a': Unable to create '/m.git/refs/heads/a.lock': File exists.",
                RemoteFailure::Unavailable,
            ),
            // Both texts are new in Git 2.56. The second is about one ref and not the repository.
            (
                "fatal: rate limited by 'https://github.com/a/b.git/', please try again in 60 seconds",
                RemoteFailure::RateLimited,
            ),
            (
                "error: fetching ref refs/heads/a failed: reference does not exist",
                RemoteFailure::Unavailable,
            ),
            (
                "fatal: repository '/srv/a.git' does not exist",
                RemoteFailure::NotFound,
            ),
            (
                "fatal: write error: No space left on device",
                RemoteFailure::DiskFull,
            ),
            (
                "fatal: unable to access 'https://github.com/a/b.git/': Could not resolve host: github.com",
                RemoteFailure::Unavailable,
            ),
        ] {
            assert_eq!(failed_with(stderr).remote_failure(), expected, "{stderr}");
        }
    }
}
