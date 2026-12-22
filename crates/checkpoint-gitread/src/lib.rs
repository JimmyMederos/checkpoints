//! checkpoint-gitread: an in-process, read-only git repository reader.
//!
//! `ckpt ws new` and the workspace recycle read a commit's tree and blobs from
//! a repository that other local users may be able to write, and a save records
//! its `HEAD`. Doing that by running `git` there runs whatever program the
//! repository's config names (filters, fsmonitor, hooks, submodule config,
//! includes). This crate reads the repository itself.
//!
//! What it answers: where the repository is ([`GitRepo::location`]), `HEAD`
//! ([`GitRepo::head`]), what commit a revision names
//! ([`GitRepo::resolve_commit`]), and a commit's tree and blobs
//! ([`GitRepo::commit_tree`], [`GitRepo::visit_tree`],
//! [`GitRepo::read_blob`]). It does not read the index, reflogs or the work
//! tree, and walks no history.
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
//!   writes, locks, creates or removes anything.
//! - **It refuses what it does not fully understand.** Every question
//!   returns `Result<_, CannotTell>` with a typed [`Reason`]. See the README for
//!   the list.
//! - **Containment.** Every read goes through directory handles obtained
//!   from the held tree (`checkpoint-fs`, no-follow on every component), so a
//!   symlink planted inside `.git` cannot redirect a read.
//!   The only ambient-path opens are the places git itself redirects by path:
//!   an absolute `gitdir:` or `commondir`, both cross-checked by directory
//!   identity, and the stores `objects/info/alternates` names, which only
//!   [`GitRepo::open_following_alternates`] reads.
//! - **Managed payload accounting.** [`Limits::memory`] is shared by one
//!   repository's managed data, retained answers and caches. Deadlines and work
//!   limits remain per call. Backend buffers, collection implementation metadata,
//!   diagnostics and runtime/allocator overhead are excluded; see the README.
//!   This is not a whole-reader heap or process-memory bound.
//! - **Verified.** Every object returned hashes to its id; pack index
//!   checksums are verified; a pack trailer must match its index.
//!
//! The environment (`GIT_DIR`, `GIT_*`) and the user and system config are
//! never read.
//!
//! The crate builds on every target; where the rooted backend is unavailable
//! every call that needs it is `CannotTell(UnsupportedPlatform)`.
#![forbid(unsafe_code)]

mod budget;
mod checkout;
mod config;
mod error;
mod fsio;
mod hash;
mod objects;
mod odb;
mod refs;
mod repo;
mod retained;

pub use budget::Limits;
pub use checkout::{TreeRow, MODE_EXEC, MODE_FILE, MODE_GITLINK, MODE_LINK};
pub use checkpoint_fs::HandleIdentity;
pub use error::{CannotTell, Detail, Reason, Result};
pub use hash::{hash_object, sha1, ObjectHasher, Oid};
pub use refs::Head;
pub use repo::{GitRepo, Location, RepoKind};
pub use retained::Retained;

/// Parser entry points exposed for the fuzz and property tests. Not part of
/// the supported API.
#[doc(hidden)]
pub mod testing {
    use crate::budget::{Budget, Limits};
    use crate::error::Result;

    /// The entries as `(section.subsection.key, value)`, in file order.
    pub fn parse_config(bytes: &[u8]) -> Result<Vec<(String, Option<String>)>> {
        Ok(
            crate::config::parse(bytes, &Budget::new(&Limits::default()))?
                .iter()
                .map(|e| (e.full_key().to_string(), e.value.clone()))
                .collect(),
        )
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

    /// The commit's tree id.
    pub fn parse_commit(bytes: &[u8]) -> Result<crate::hash::Oid> {
        crate::objects::parse_commit(bytes)
    }

    pub fn apply_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>> {
        crate::odb::apply_delta(base, delta, &Budget::new(&Limits::default())).map(|v| v.to_vec())
    }

    pub fn inflate(input: &[u8], limit: usize) -> Result<Vec<u8>> {
        crate::odb::inflate_for_testing(input, limit, "fuzz")
    }
}
