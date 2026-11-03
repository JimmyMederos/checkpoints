//! checkpoint-gitread: an in-process, read-only git repository reader.
//!
//! Checkpoints works alongside git: agents and developers use git on the same
//! trees. To protect what git is holding (unpushed commits, staged blobs,
//! stashes, reflog-only work) the workspace verbs have to read git's state.
//! Doing that by running `git` on a tree that other local users can write
//! runs whatever program the repository's config names (filters, fsmonitor,
//! hooks, submodule config, includes). This crate reads the repository itself.
//!
//! # Guarantees
//!
//! - **It never executes anything.** There is no `std::process` and no
//!   `exec` anywhere in the crate; config values are read as data and never
//!   interpreted. `tests/no_exec.rs` runs the whole API under `strace` and
//!   asserts the only `execve` is the test binary itself, and
//!   `tests/hostile_markers.rs` runs it over a repository that names a marker
//!   program at every hook point git has.
//! - **It is read-only.** Every open is read-only and no-follow; it never
//!   writes, locks, creates or removes anything (not even the index refresh
//!   `git status` does).
//! - **It refuses what it does not fully understand.** Every question
//!   returns `Result<_, CannotTell>` with a typed [`Reason`]. See the README for
//!   the list. A caller that deletes on the strength of an answer must treat
//!   every `Err` as "do not".
//! - **Containment.** Every read goes through directory handles obtained
//!   from the held tree (`checkpoint-fs`, no-follow on every component), so a
//!   symlink planted inside `.git` or the work tree cannot redirect a read.
//!   The only ambient-path opens are the two places git itself redirects by
//!   path (an absolute `gitdir:` and an absolute `commondir`), and both are
//!   cross-checked by directory identity.
//! - **Managed payload accounting.** [`Limits::memory`] is shared by one
//!   repository's managed data, retained answers and caches. Deadlines and work
//!   limits remain per call. Backend buffers, collection implementation metadata,
//!   diagnostics and runtime/allocator overhead are excluded; see the README.
//!   This is not a whole-reader heap or process-memory bound.
//! - **Verified.** Every object returned hashes to its id; the index and pack
//!   index checksums are verified; a pack trailer must match its index.
//!
//! # Differences from git (deliberate)
//!
//! - No filter, no `autocrlf`/`eol`/attribute processing: raw bytes are
//!   compared. A file git would call clean only after conversion reads as
//!   modified when its stat is stale. That is the safe direction.
//! - No ignore rules: [`GitRepo::untracked`] lists every file that is not in
//!   the index.
//! - Submodule and nested-repository contents are not examined.
//! - Environment variables (`GIT_DIR`, `GIT_*`) and the user and system
//!   config are never read.
//!
//! # Platform
//!
//! The work-tree comparison uses the stat fields `checkpoint-fs` reports (full
//! on Linux). Where a field is missing (Windows) the stat shortcut is skipped
//! and the file is hashed, which is slower but never wrong. The crate builds
//! on every target; where the rooted backend is unavailable (macOS today)
//! every call that needs it is `CannotTell(UnsupportedPlatform)`.
#![forbid(unsafe_code)]

mod budget;
mod checkout;
mod config;
mod error;
mod fsio;
mod hash;
mod history;
mod index;
mod objects;
mod odb;
mod reflog;
mod refs;
mod repo;
mod retained;
mod status;

pub use budget::Limits;
pub use checkout::{TreeRow, MODE_EXEC, MODE_FILE, MODE_GITLINK, MODE_LINK};
pub use checkpoint_fs::HandleIdentity;
pub use config::{Config, ConfigEntry, ConfigKey, ConfigOrigin};
pub use error::{CannotTell, Detail, Reason, Result};
pub use hash::{hash_object, sha1, ObjectHasher, Oid, EMPTY_BLOB};
pub use history::{
    shorten_ref, BranchConfig, Reach, ReachOpts, RefSet, ReflogScope, Remote, StashEntry, Upstream,
    WorktreeInfo,
};
pub use index::{Index, IndexEntry};
pub use reflog::ReflogEntry;
pub use refs::{Head, Ref, RefList};
pub use repo::{GitRepo, Location, RepoKind};
pub use retained::Retained;
pub use status::{
    ChangeKind, StagedChange, StagedChanges, StagedDivergence, Status, StatusOptions,
    WorktreeChange, WorktreeChangeKind,
};

/// Parser entry points exposed for the fuzz and property tests. Not part of
/// the supported API.
#[doc(hidden)]
pub mod testing {
    use crate::budget::{Budget, Limits};
    use crate::error::Result;

    pub fn parse_index(bytes: &[u8]) -> Result<crate::Retained<crate::index::Index>> {
        crate::index::parse_index(bytes, None, &Budget::new(&Limits::default()))
    }

    pub fn parse_config(bytes: &[u8]) -> Result<crate::Retained<Vec<crate::config::ConfigEntry>>> {
        crate::config::parse(
            bytes,
            crate::config::ConfigOrigin::Common,
            &Budget::new(&Limits::default()),
        )
    }

    pub fn parse_reflog(bytes: &[u8]) -> Result<crate::Retained<Vec<crate::reflog::ReflogEntry>>> {
        crate::reflog::parse_reflog("fuzz", bytes, &Budget::new(&Limits::default()))
    }

    pub fn parse_ref_content(bytes: &[u8]) -> Result<bool> {
        crate::refs::parse_ref_content(
            "fuzz",
            bytes,
            crate::error::Reason::BadRef,
            &Budget::new(&Limits::default()),
        )
        .map(|r| matches!(r, crate::refs::Raw::Symbolic(_)))
    }

    /// Returns (entries parsed, ok) for a tree object body.
    /// Uses an isolated default budget; this is not a retained reader call.
    pub fn parse_tree(bytes: &[u8]) -> Result<usize> {
        crate::objects::validate_tree_count(bytes, &Budget::new(&Limits::default()))
    }

    pub fn parse_commit(bytes: &[u8]) -> Result<(crate::hash::Oid, usize)> {
        crate::objects::parse_commit(bytes, &Budget::new(&Limits::default()))
            .map(|c| (c.tree, c.parents.len()))
    }

    pub fn apply_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>> {
        crate::odb::apply_delta(base, delta, &Budget::new(&Limits::default())).map(|v| v.to_vec())
    }

    pub fn inflate(input: &[u8], limit: usize) -> Result<Vec<u8>> {
        crate::odb::inflate_for_testing(input, limit, "fuzz")
    }
}
