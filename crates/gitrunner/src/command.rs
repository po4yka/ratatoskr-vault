//! The closed vocabulary of Git subcommands Vault may execute.
//!
//! The set is deliberately tiny and grows only when a plan item names a new operation. Because
//! construction is an enum rather than strings, a subcommand outside the allowlist is
//! unrepresentable at the type level; [`Subcommand::ALL`] feeds the runtime allowlist check in
//! [`crate::RunConfig`].

/// A Git subcommand the runner knows how to build arguments for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Subcommand {
    /// `git init` — create an empty bare restore destination.
    Init,
    /// `git version` — the capability probe used by startup checks and tests.
    Version,
    /// `git fsck` — object-database integrity verification.
    Fsck,
    /// `git fetch` — update an existing mirror from a validated source.
    Fetch,
    /// `git rev-list` — enumerate commits for ref-set evidence.
    RevList,
    /// `git clone` — create a mirror of a validated source at a confined destination.
    CloneMirror,
    /// `git show-ref` — list every ref in the current repository.
    ShowRef,
    /// `git bundle` — create a portable snapshot bundle.
    Bundle,
    /// `git ls-remote` — bounded ref-only sibling discovery.
    LsRemote,
    /// `git remote` — change the source that a mirror names.
    Remote,
}

impl Subcommand {
    /// Every subcommand, so the allowlist can never grow silently. The array length is the
    /// documented count; adding a variant without extending it does not compile.
    pub const ALL: [Self; 10] = [
        Self::Init,
        Self::Version,
        Self::Fsck,
        Self::Fetch,
        Self::RevList,
        Self::CloneMirror,
        Self::ShowRef,
        Self::Bundle,
        Self::LsRemote,
        Self::Remote,
    ];

    /// The literal argument word handed to the Git binary.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Init => "init",
            Self::Version => "version",
            Self::Fsck => "fsck",
            Self::Fetch => "fetch",
            Self::RevList => "rev-list",
            Self::CloneMirror => "clone",
            Self::ShowRef => "show-ref",
            Self::Bundle => "bundle",
            Self::LsRemote => "ls-remote",
            Self::Remote => "remote",
        }
    }
}

/// One fully described Git invocation: subcommand plus typed arguments.
///
/// Arguments are produced only by the builders in this module; there is no public constructor
/// accepting raw strings for the operations Vault runs, so shell-shaped or option-shaped input
/// cannot enter an argument vector by accident.
#[derive(Debug, Clone)]
pub struct GitOperation {
    subcommand: Subcommand,
    arguments: Vec<std::ffi::OsString>,
    /// The remote this operation contacts. It decides the transport Git may use and the one host
    /// the credential helper answers for.
    source: Option<crate::SourceUrl>,
    credentials: Option<crate::credentials::Credentials>,
    /// What the child reads. When it is empty, stdin stays open and nothing comes.
    input: Vec<u8>,
}

impl GitOperation {
    /// The subcommand this operation executes (the allowlist gate reads it).
    #[must_use]
    pub const fn subcommand(&self) -> Subcommand {
        self.subcommand
    }

    /// The typed arguments following the subcommand word.
    #[must_use]
    pub fn arguments(&self) -> &[std::ffi::OsString] {
        &self.arguments
    }

    /// Attaches credential material delivered out of band at run time.
    #[must_use]
    pub fn with_credentials(mut self, credentials: crate::Credentials) -> Self {
        self.credentials = Some(credentials);
        self
    }

    /// The remote that the operation contacts, or nothing for a local one.
    #[must_use]
    pub const fn source(&self) -> Option<&crate::SourceUrl> {
        self.source.as_ref()
    }

    pub(crate) const fn credentials(&self) -> Option<&crate::credentials::Credentials> {
        self.credentials.as_ref()
    }

    pub(crate) fn input(&self) -> &[u8] {
        &self.input
    }

    /// `git version`.
    #[must_use]
    pub fn version() -> Self {
        Self {
            subcommand: Subcommand::Version,
            arguments: Vec::new(),
            source: None,
            credentials: None,
            input: Vec::new(),
        }
    }

    /// `git fsck --full` — full object-database connectivity and validity check.
    #[must_use]
    pub fn fsck_full() -> Self {
        Self {
            subcommand: Subcommand::Fsck,
            arguments: vec![std::ffi::OsString::from("--full")],
            source: None,
            credentials: None,
            input: Vec::new(),
        }
    }

    /// `git fetch -- <source> +refs/*:refs/*` — update a mirror with every ref from `source`.
    #[must_use]
    pub fn fetch_all(source: &crate::url::SourceUrl) -> Self {
        Self {
            subcommand: Subcommand::Fetch,
            arguments: vec![
                std::ffi::OsString::from("--"),
                std::ffi::OsString::from(source.as_str()),
                std::ffi::OsString::from("+refs/*:refs/*"),
            ],
            source: Some(source.clone()),
            credentials: None,
            input: Vec::new(),
        }
    }

    /// `git fetch --prune -- <source> +refs/*:refs/*` — the same, and first remove every ref that
    /// `source` no longer has. Git frees a name this way that a deleted ref blocks.
    #[must_use]
    pub fn fetch_all_and_prune(source: &crate::url::SourceUrl) -> Self {
        let mut operation = Self::fetch_all(source);
        operation
            .arguments
            .insert(0, std::ffi::OsString::from("--prune"));
        operation
    }

    /// `git rev-list --all` — every commit reachable from any ref.
    #[must_use]
    pub fn rev_list_all() -> Self {
        Self {
            subcommand: Subcommand::RevList,
            arguments: vec![std::ffi::OsString::from("--all")],
            source: None,
            credentials: None,
            input: Vec::new(),
        }
    }

    /// `git rev-list --objects --all` — every object with its path, for completeness evidence.
    #[must_use]
    pub fn rev_list_all_objects() -> Self {
        Self {
            subcommand: Subcommand::RevList,
            arguments: vec![
                std::ffi::OsString::from("--objects"),
                std::ffi::OsString::from("--all"),
            ],
            source: None,
            credentials: None,
            input: Vec::new(),
        }
    }

    /// `git rev-list --count --objects --all` — how many objects are reachable, as one number.
    ///
    /// The list itself has no useful output cap: it grows with the repository.
    #[must_use]
    pub fn count_all_objects() -> Self {
        Self {
            subcommand: Subcommand::RevList,
            arguments: vec![
                std::ffi::OsString::from("--count"),
                std::ffi::OsString::from("--objects"),
                std::ffi::OsString::from("--all"),
            ],
            source: None,
            credentials: None,
            input: Vec::new(),
        }
    }

    /// `git rev-list --max-parents=0 --stdin` — the first commits of the history that leads to
    /// these objects.
    ///
    /// The object ids go to the stdin of Git, one in each line. Nothing is built from a word that
    /// is not a full hexadecimal id, because Git also reads options there.
    #[must_use]
    pub fn first_commits<'a>(objects: impl IntoIterator<Item = &'a str>) -> Option<Self> {
        let mut input = Vec::new();
        for object in objects {
            let hex = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
            if !matches!(object.len(), 40 | 64) || !object.bytes().all(hex) {
                return None;
            }
            input.extend_from_slice(object.as_bytes());
            input.push(b'\n');
        }
        (!input.is_empty()).then(|| Self {
            subcommand: Subcommand::RevList,
            arguments: vec![
                std::ffi::OsString::from("--max-parents=0"),
                std::ffi::OsString::from("--stdin"),
            ],
            source: None,
            credentials: None,
            input,
        })
    }

    /// `git clone --mirror -- <source> <destination>` — the initial mirror operation.
    ///
    /// Both inputs arrive pre-validated: `source` through [`crate::SourceUrl`], `destination`
    /// through [`crate::ConfinedPath`].
    #[must_use]
    pub fn clone_mirror(
        source: &crate::url::SourceUrl,
        destination: &crate::confine::ConfinedPath,
    ) -> Self {
        Self {
            subcommand: Subcommand::CloneMirror,
            arguments: vec![
                std::ffi::OsString::from("--mirror"),
                std::ffi::OsString::from("--"),
                std::ffi::OsString::from(source.as_str()),
                destination.as_path().as_os_str().to_os_string(),
            ],
            source: Some(source.clone()),
            credentials: None,
            input: Vec::new(),
        }
    }

    /// `git show-ref` — every ref with its object id, one `oid refname` pair per line.
    #[must_use]
    pub fn show_ref() -> Self {
        Self {
            subcommand: Subcommand::ShowRef,
            arguments: Vec::new(),
            source: None,
            credentials: None,
            input: Vec::new(),
        }
    }

    /// `git bundle create <destination> --all` — full portable evidence for every mirror ref.
    #[must_use]
    pub fn bundle_create(destination: &crate::ConfinedPath) -> Self {
        Self {
            subcommand: Subcommand::Bundle,
            arguments: vec![
                std::ffi::OsString::from("create"),
                destination.as_path().as_os_str().to_os_string(),
                std::ffi::OsString::from("--all"),
            ],
            source: None,
            credentials: None,
            input: Vec::new(),
        }
    }

    /// `git init --bare` in the runner's confined working directory.
    #[must_use]
    pub fn init_bare() -> Self {
        Self {
            subcommand: Subcommand::Init,
            arguments: vec![std::ffi::OsString::from("--bare")],
            source: None,
            credentials: None,
            input: Vec::new(),
        }
    }

    /// `git bundle verify <bundle>` against a confined local artifact.
    #[must_use]
    pub fn bundle_verify(bundle: &crate::ConfinedPath) -> Self {
        Self {
            subcommand: Subcommand::Bundle,
            arguments: vec![
                std::ffi::OsString::from("verify"),
                bundle.as_path().as_os_str().to_os_string(),
            ],
            source: None,
            credentials: None,
            input: Vec::new(),
        }
    }

    /// `git fetch <bundle> +refs/*:refs/*` from a confined local artifact only.
    #[must_use]
    pub fn fetch_bundle(bundle: &crate::ConfinedPath) -> Self {
        Self {
            subcommand: Subcommand::Fetch,
            arguments: vec![
                bundle.as_path().as_os_str().to_os_string(),
                std::ffi::OsString::from("+refs/*:refs/*"),
            ],
            source: None,
            credentials: None,
            input: Vec::new(),
        }
    }

    /// `git ls-remote -- <source>` — read remote refs without creating a repository or checkout.
    #[must_use]
    pub fn ls_remote(source: &crate::SourceUrl) -> Self {
        Self {
            subcommand: Subcommand::LsRemote,
            arguments: vec![
                std::ffi::OsString::from("--"),
                std::ffi::OsString::from(source.as_str()),
            ],
            source: Some(source.clone()),
            credentials: None,
            input: Vec::new(),
        }
    }

    /// `git remote set-url -- origin <source>` — follow a renamed repository.
    ///
    /// It contacts nobody. A fetch names its source itself; Git LFS reads this one.
    #[must_use]
    pub fn set_origin(source: &crate::SourceUrl) -> Self {
        Self {
            subcommand: Subcommand::Remote,
            arguments: vec![
                std::ffi::OsString::from("set-url"),
                std::ffi::OsString::from("--"),
                std::ffi::OsString::from("origin"),
                std::ffi::OsString::from(source.as_str()),
            ],
            source: None,
            credentials: None,
            input: Vec::new(),
        }
    }
}

impl core::fmt::Display for Subcommand {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}
