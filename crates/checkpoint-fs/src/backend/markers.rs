//! Distinguished marker error types: the error layer (`crate::error::io`)
//! recognises them by type and maps each to its typed refusal.

/// A DISTINGUISHED marker error type: ONLY the fallback backend's refusals
/// carry it, so the error layer maps exactly those to the typed
/// `fs/platform-unavailable` verdict — generic Unsupported errors from any
/// other source keep their own spelling (a blanket kind-mapping would
/// misdiagnose unrelated unsupported operations as whole-platform gaps).
#[derive(Debug)]
pub struct PlatformGap(pub &'static str);

impl std::fmt::Display for PlatformGap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: ckpt cannot do this safely on this platform yet (there is no filesystem backend that guarantees it stays inside the directory)",
            self.0
        )
    }
}

impl std::error::Error for PlatformGap {}

/// A DISTINGUISHED marker error type for an entry reached under a name that
/// is not its own (a Windows bind link): the error layer maps `Crossed` to
/// `fs/mount-boundary` and `CannotTell` to `fs/mount-guard-unavailable`, the
/// codes a mount crossing has on Linux and macOS.
#[derive(Debug)]
pub enum NameCrossing {
    /// The entry opened is not the held directory's own entry of that name.
    Crossed,
    /// The filesystem could not answer, so it is not known.
    CannotTell(String),
}

impl std::fmt::Display for NameCrossing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NameCrossing::Crossed => f.write_str(
                "the name leads outside the directory (a bind link or another virtualized name)",
            ),
            NameCrossing::CannotTell(why) => write!(
                f,
                "cannot show that the name is the directory's own entry: {why}"
            ),
        }
    }
}

impl std::error::Error for NameCrossing {}

/// A DISTINGUISHED marker error type for what a workspace removal or a
/// private directory refuses (Windows parity B5, B6). The error layer maps
/// each to its own `fs/` code; see [`crate::error::io`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceRefusal {
    /// A directory compares names exactly (NTFS per-directory case
    /// sensitivity): `fs/case-sensitive-directory`.
    CaseSensitive,
    /// A reparse point whose tag is not a name surrogate (a cloud files
    /// placeholder, WOF, dedup, an AF_UNIX socket, a container layer): the
    /// entry is not a link to remove as a link, and removing it may act
    /// elsewhere (a cloud placeholder's delete reaches the cloud):
    /// `fs/reparse-point-refused`. Carries the tag.
    ReparseTag(u32),
    /// The volume cannot delete with the semantics a workspace removal
    /// needs (`FileDispositionInfoEx` with POSIX semantics and
    /// ignore-read-only); there is no fallback that changes the entry first:
    /// `fs/delete-semantics-unavailable`. Carries the system's code.
    DeleteSemantics(i32),
    /// A private directory (B5) whose owner or access list is not exactly
    /// what ckpt created it with: `fs/private-dir-changed`. Says what.
    PrivateDirChanged(String),
    /// Not a local, fixed NTFS volume: `fs/unsupported-volume`. Says what it is.
    Volume(String),
    /// Inside a cloud files sync root (OneDrive or another sync client):
    /// `fs/cloud-sync-root`. Says how it was seen.
    CloudSync(String),
}

impl std::fmt::Display for WorkspaceRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WorkspaceRefusal::CaseSensitive => {
                f.write_str("the directory compares names exactly (case-sensitive)")
            }
            WorkspaceRefusal::ReparseTag(tag) => write!(
                f,
                "a reparse point that is not a link (tag {tag:#010x}: a cloud files placeholder, \
                 a compressed or deduplicated file, a socket or a container layer)"
            ),
            WorkspaceRefusal::DeleteSemantics(code) => write!(
                f,
                "the volume does not delete with POSIX semantics and ignore-read-only (system \
                 error {code}), so nothing is deleted"
            ),
            WorkspaceRefusal::PrivateDirChanged(why) => {
                write!(f, "the private directory's access list changed: {why}")
            }
            WorkspaceRefusal::Volume(why) => write!(f, "{why}"),
            WorkspaceRefusal::CloudSync(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for WorkspaceRefusal {}

impl WorkspaceRefusal {
    /// This refusal as an `io::Error` that carries it.
    pub fn into_io(self) -> std::io::Error {
        std::io::Error::other(self)
    }
}

/// A DISTINGUISHED marker error type for a file system call that waited for
/// another program longer than it may ([`crate::wait_limit`]) and was ended:
/// what it was to do has not happened. The error layer maps it to
/// `fs/held-open`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeldUp {
    /// How long it waited.
    pub waited: std::time::Duration,
}

impl std::fmt::Display for HeldUp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Windows waited {:.1} s for another program to let go of it, and the program did not answer",
            self.waited.as_secs_f64()
        )
    }
}

impl std::error::Error for HeldUp {}
