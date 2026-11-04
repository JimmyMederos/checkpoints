//! History questions: reachability, reflogs, stashes, the worktree registry,
//! remotes and upstreams.
//!
//! Reachability is exact: the commits reachable from the included set and not
//! from the excluded set are found by closing the excluded set first, then
//! walking the included set around it. There is no date heuristic, so clock
//! skew cannot change an answer. Shallow repositories are refused.

use crate::hash::Oid;
use crate::refs::Head;

mod reach;
mod reflogs;
mod topology;
pub use topology::shorten_ref;

/// A selector of commits, the way `git rev-list` spells them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefSet {
    /// `HEAD` (nothing when unborn).
    Head,
    /// `--branches`
    Heads,
    /// `--tags`
    Tags,
    /// `--remotes`
    Remotes,
    /// `--glob='refs/*'`
    AllRefs,
    /// One object (peeled to a commit; a tree or blob selects nothing).
    Oid(Oid),
    /// One full ref name (nothing when it does not exist).
    Ref(String),
}

/// Options of a reachability query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReachOpts {
    /// Record at most this many ids (the count is always exact).
    pub max_ids: usize,
}

impl Default for ReachOpts {
    fn default() -> Self {
        ReachOpts { max_ids: 10_000 }
    }
}

/// Commits reachable from the included set and not from the excluded set.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Reach {
    pub count: u64,
    /// Sorted by id; at most `max_ids` of them.
    pub ids: Vec<Oid>,
    pub ids_truncated: bool,
}

/// Which reflogs [`GitRepo::reflog_only`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReflogScope {
    /// What `git rev-list --single-worktree --reflog` reads: this worktree's `HEAD`
    /// reflog and every ref's reflog.
    Current,
    /// Also every other linked worktree's `HEAD` reflog and `HEAD`, and the
    /// main worktree's: commits only a sibling worktree holds are at risk too.
    AllWorktrees,
}

/// One `refs/stash` entry. Index 0 is the newest (`stash@{0}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashEntry {
    pub index: usize,
    pub oid: Oid,
    pub message: String,
    pub time: i64,
}

/// A registered worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    /// The registry id; `None` for the main worktree.
    pub id: Option<String>,
    /// The work-tree path as recorded (`None` when only the held tree can
    /// say: a standalone repository's own tree).
    pub path: Option<String>,
    pub head: Head,
    pub is_main: bool,
    pub is_current: bool,
    /// The lock reason (empty string when locked without one).
    pub locked: Option<String>,
}

/// A configured remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub name: String,
    pub urls: Vec<String>,
    pub push_urls: Vec<String>,
    pub fetch: Vec<String>,
}

/// `branch.<name>.remote` and `.merge`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BranchConfig {
    pub remote: Option<String>,
    pub merge: Option<String>,
}

/// What `@{upstream}` names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upstream {
    pub remote: String,
    pub merge: String,
    /// The local tracking ref the remote's fetch refspecs map `merge` to.
    pub tracking_ref: Option<String>,
    /// Its tip, when the ref exists.
    pub tracking_oid: Option<Oid>,
}
