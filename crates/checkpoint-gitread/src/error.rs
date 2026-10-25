//! The one failure type of the reader: "cannot tell".
//!
//! Every function in this crate either gives an answer it can stand behind or
//! fails with a [`CannotTell`] carrying a typed [`Reason`]. There is no
//! "best effort" answer and no partial result: a caller that deletes files on
//! the strength of an answer must be able to treat every `Err` as "do not".

use std::fmt;

/// Why the reader will not answer. Stable, matchable, and each one is a
/// refusal that a test provokes (see `tests/refusals.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Reason {
    /// The held tree has no `.git`.
    NotARepository,
    /// `.git` is a file that cannot be verified to belong to this tree.
    BadGitFile,
    /// A linked-worktree registry entry is inconsistent.
    Worktree,
    /// Something in the git directory has a type we do not expect (a symlink
    /// where a directory belongs, a socket, ...).
    Layout,
    /// `extensions.splitIndex` / a `link` index extension.
    SplitIndex,
    /// A sparse index (`sdir` extension or a directory entry in the index).
    SparseIndex,
    /// SHA-256 repository.
    Sha256,
    /// reftable ref storage.
    Reftable,
    /// Partial clone (promisor remote or `.promisor` pack).
    PartialClone,
    /// `extensions.*` we do not know.
    UnknownExtension,
    /// `core.repositoryformatversion` we do not know.
    UnknownFormatVersion,
    /// A bare repository (or `core.bare = true`).
    BareRepository,
    /// `refs/replace/*` exists.
    ReplaceRefs,
    /// `info/grafts` exists.
    Grafts,
    /// A shallow repository, for a question that walks history.
    Shallow,
    /// `objects/info/alternates`.
    Alternates,
    /// `HEAD` is not a ref line or an object id.
    GarbageHead,
    /// A ref file or ref name we do not understand.
    BadRef,
    /// `packed-refs` does not parse.
    BadPackedRefs,
    /// A reflog line does not parse.
    BadReflog,
    /// An object that must exist does not.
    MissingObject,
    /// An object does not hash to its id, or does not parse.
    CorruptObject,
    /// SHA-1 collision detection reported a supported attack condition.
    HashCollision,
    /// The index does not parse or fails its checksum.
    CorruptIndex,
    /// An index shape we do not read (version, extension, flags, mode).
    UnsupportedIndex,
    /// A pack or its index does not parse.
    CorruptPack,
    /// A pack's checksum does not match its index.
    PackChecksum,
    /// A zlib stream expands past its declared size or the limit.
    InflateBomb,
    /// A delta chain longer than the limit.
    DeltaTooDeep,
    /// A cycle (symbolic refs, deltas).
    Cycle,
    /// The config file does not parse as plain git config.
    BadConfig,
    /// The config file includes another (`include`, `includeIf`).
    ConfigInclude,
    /// A config value we depend on is not understood.
    ConfigValue,
    /// A path the reader refuses to touch (non-UTF-8 where it must be text,
    /// `.git` or `..` components, over-long).
    UnsupportedPath,
    /// The wall-clock budget ran out.
    BudgetTime,
    /// The memory budget ran out.
    BudgetMemory,
    /// One thing (a file, an object) is larger than its cap.
    BudgetSize,
    /// A count (commits, entries, refs) is larger than its cap.
    BudgetCount,
    /// An I/O error that is not "absent".
    Io,
    /// This platform's rooted backend cannot do what is needed.
    UnsupportedPlatform,
    /// Anything else we deliberately do not handle.
    Unsupported,
}

impl Reason {
    /// A stable kebab-case code, `gitread/<name>`.
    pub fn code(self) -> &'static str {
        use Reason::*;
        match self {
            NotARepository => "gitread/not-a-repository",
            BadGitFile => "gitread/bad-gitfile",
            Worktree => "gitread/worktree-registry",
            Layout => "gitread/layout",
            SplitIndex => "gitread/split-index",
            SparseIndex => "gitread/sparse-index",
            Sha256 => "gitread/sha256",
            Reftable => "gitread/reftable",
            PartialClone => "gitread/partial-clone",
            UnknownExtension => "gitread/unknown-extension",
            UnknownFormatVersion => "gitread/unknown-format-version",
            BareRepository => "gitread/bare",
            ReplaceRefs => "gitread/replace-refs",
            Grafts => "gitread/grafts",
            Shallow => "gitread/shallow",
            Alternates => "gitread/alternates",
            GarbageHead => "gitread/garbage-head",
            BadRef => "gitread/bad-ref",
            BadPackedRefs => "gitread/bad-packed-refs",
            BadReflog => "gitread/bad-reflog",
            MissingObject => "gitread/missing-object",
            CorruptObject => "gitread/corrupt-object",
            HashCollision => "gitread/hash-collision",
            CorruptIndex => "gitread/corrupt-index",
            UnsupportedIndex => "gitread/unsupported-index",
            CorruptPack => "gitread/corrupt-pack",
            PackChecksum => "gitread/pack-checksum",
            InflateBomb => "gitread/inflate-bomb",
            DeltaTooDeep => "gitread/delta-too-deep",
            Cycle => "gitread/cycle",
            BadConfig => "gitread/bad-config",
            ConfigInclude => "gitread/config-include",
            ConfigValue => "gitread/config-value",
            UnsupportedPath => "gitread/unsupported-path",
            BudgetTime => "gitread/budget-time",
            BudgetMemory => "gitread/budget-memory",
            BudgetSize => "gitread/budget-size",
            BudgetCount => "gitread/budget-count",
            Io => "gitread/io",
            UnsupportedPlatform => "gitread/unsupported-platform",
            Unsupported => "gitread/unsupported",
        }
    }
}

/// Bounded diagnostic text held inline, without retaining a heap allocation.
///
/// At most [`Detail::CAPACITY`] UTF-8 bytes are retained. Longer input is
/// truncated at a character boundary and ends in `...`; the typed [`Reason`]
/// remains authoritative. Formatting an input before construction may still
/// allocate transiently; construction from a string slice and cloning do not.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Detail {
    bytes: [u8; Self::CAPACITY],
    len: u8,
}

impl Detail {
    /// Maximum retained diagnostic bytes. Keeps the entire refusal below
    /// 128 bytes, including its typed reason, on supported targets.
    pub const CAPACITY: usize = 112;

    fn new(text: &str) -> Detail {
        let mut bytes = [0; Self::CAPACITY];
        let mut end = text.len().min(Self::CAPACITY);
        let truncated = text.len() > Self::CAPACITY;
        if truncated {
            end -= 3;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
        }
        bytes[..end].copy_from_slice(&text.as_bytes()[..end]);
        if truncated {
            bytes[end..end + 3].copy_from_slice(b"...");
            end += 3;
        }
        Detail {
            bytes,
            len: end as u8,
        }
    }

    /// The retained, valid UTF-8 diagnostic prefix.
    pub fn as_str(&self) -> &str {
        // Construction alone sets the private bytes and length, preserving UTF-8.
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).expect("diagnostic text is UTF-8")
    }
}

impl std::ops::Deref for Detail {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for Detail {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for Detail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for Detail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl PartialEq<&str> for Detail {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

/// The reader does not know the answer, and says why.
///
/// Diagnostic text is bounded and may be truncated; match [`Reason`] for
/// control flow. Literal emergency refusals and clones require no allocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CannotTell {
    pub reason: Reason,
    pub detail: Detail,
}

impl CannotTell {
    pub fn new(reason: Reason, detail: impl AsRef<str>) -> CannotTell {
        CannotTell {
            reason,
            detail: Detail::new(detail.as_ref()),
        }
    }
}

impl fmt::Display for CannotTell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot tell ({}): {}", self.reason.code(), self.detail)
    }
}

impl std::error::Error for CannotTell {}

pub type Result<T> = std::result::Result<T, CannotTell>;

pub(crate) fn ct<T>(reason: Reason, detail: impl AsRef<str>) -> Result<T> {
    Err(CannotTell::new(reason, detail))
}

/// An I/O error that is not "absent" is a refusal, not a guess.
pub(crate) fn io_err(e: &std::io::Error, what: &str) -> CannotTell {
    if e.kind() == std::io::ErrorKind::Unsupported {
        return CannotTell::new(Reason::UnsupportedPlatform, format!("{what}: {e}"));
    }
    CannotTell::new(Reason::Io, format!("{what}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_diagnostics_are_bounded_inline_values() {
        assert!(!std::mem::needs_drop::<Detail>());
        assert!(!std::mem::needs_drop::<CannotTell>());
        assert!(std::mem::size_of::<CannotTell>() <= 128);
        let text = "x".repeat(Detail::CAPACITY + 1000);
        let err = CannotTell::new(Reason::BudgetMemory, &text);
        assert_eq!(err.detail.len(), Detail::CAPACITY);
        assert!(err.detail.ends_with("..."));
        let cloned = err.clone();
        assert_eq!(err, cloned);
        assert_ne!(err.detail.as_ptr(), cloned.detail.as_ptr());
        assert_eq!(cloned.reason, Reason::BudgetMemory);
    }

    #[test]
    fn diagnostic_truncation_preserves_utf8_and_exact_boundary() {
        let exact = "é".repeat(Detail::CAPACITY / 2);
        assert_eq!(CannotTell::new(Reason::Io, &exact).detail.as_str(), exact);
        for prefix in 0..4 {
            let text = format!("{}{}", "x".repeat(prefix), "🦀".repeat(40));
            let detail = CannotTell::new(Reason::Io, &text).detail;
            assert!(detail.len() <= Detail::CAPACITY);
            assert!(detail.ends_with("..."));
            let prefix = &detail[..detail.len() - 3];
            assert!(text.starts_with(prefix));
        }
    }

    #[test]
    fn literal_emergency_refusals_keep_their_reason_and_text() {
        for reason in [Reason::BudgetMemory, Reason::HashCollision] {
            let err = CannotTell::new(reason, "emergency refusal");
            assert_eq!(err.reason, reason);
            assert_eq!(err.detail, "emergency refusal");
            assert_eq!(err.clone(), err);
        }
    }
}
