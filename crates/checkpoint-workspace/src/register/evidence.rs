//! What a resume finds (design section 4), read-only: facts, with git's
//! Unknown kept explicit, never a verdict.

use std::path::{Path, PathBuf};

use super::admin::{self, HeadSpec};
use super::gitio::{self, Answer, Head};
use crate::registry::{RegisterInfo, CREATE_DONE, PHASE_PLACED, PHASE_PLACING};

/// The PLACING sentinel's name inside the staging container S.
pub(crate) const SENTINEL: &str = "placing";

/// What stands at the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Target {
    Absent,
    /// A tree carrying this operation's marker.
    Ours,
    /// Something else.
    Other,
}

/// What the operation planned, from its record.
pub(crate) struct Planned<'a> {
    pub common: &'a Path,
    pub target: &'a Path,
    pub staging: &'a Path,
    pub lock: &'a str,
    pub commit: &'a str,
    pub head: HeadSpec,
    /// The branch the registration names, if any, and whether this
    /// operation creates it.
    pub branch: Option<&'a str>,
    pub new_branch: bool,
    pub register: &'a RegisterInfo,
}

/// The facts.
#[derive(Debug, Clone)]
pub(crate) struct Evidence {
    pub phase: String,
    /// P is there.
    pub private: bool,
    /// S is there, its sentinel, its tree.
    pub staging: bool,
    pub sentinel: bool,
    pub staged_tree: bool,
    pub target: Target,
    /// Where the branch is (`None`: no branch planned).
    pub branch: Option<Answer<String>>,
    /// A git ref lock on the branch.
    pub branch_lock: Option<Answer<PathBuf>>,
    /// Every published admin directory carrying this operation's lock.
    pub admins: Answer<Vec<PathBuf>>,
    /// Of the one found: its HEAD, whether it is still exactly what was
    /// published, and (the tree at the target being ours) the two-way link.
    pub head: Option<Answer<Head>>,
    pub pristine: Option<Answer<bool>>,
    pub link: Option<Answer<bool>>,
    /// Another worktree that has the branch checked out.
    pub in_use: Option<Answer<Option<PathBuf>>>,
}

/// R3.1: once the sentinel exists, or the record says placing, placed or
/// done, the tree may have been public, for the rest of the operation.
/// (`CREATE_DONE` and `RESTORE_DONE` are the same word.)
pub(crate) fn may_have_been_public(phase: &str, sentinel: bool) -> bool {
    sentinel || matches!(phase, PHASE_PLACING | PHASE_PLACED | CREATE_DONE)
}

impl Evidence {
    pub(crate) fn may_have_been_public(&self) -> bool {
        may_have_been_public(&self.phase, self.sentinel)
    }

    /// The one published admin directory, when exactly one was found.
    pub(crate) fn admin(&self) -> Option<&Path> {
        match &self.admins {
            Answer::Yes(found) if found.len() == 1 => Some(&found[0]),
            _ => None,
        }
    }
}

/// A target that is a symbolic link is never the run's (H160), wherever it
/// points.
pub(crate) fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Gather the facts. `target` says what stands at the target (the caller
/// knows its marker or identity rules).
pub(crate) fn gather(planned: &Planned<'_>, phase: &str, target: Target) -> Evidence {
    let private = exists(Path::new(&planned.register.private));
    let staging = exists(planned.staging);
    let sentinel = exists(&planned.staging.join(SENTINEL));
    let staged_tree = exists(&planned.staging.join("tree"));
    let branch = planned.branch.map(|b| gitio::branch_tip(planned.common, b));
    let branch_lock = planned
        .branch
        .filter(|_| planned.new_branch)
        .map(|b| gitio::branch_lock(planned.common, b));
    let admins = admin::find_by_lock(planned.common, planned.lock);
    let single = match &admins {
        Answer::Yes(found) if found.len() == 1 => Some(found[0].clone()),
        _ => None,
    };
    let head = single.as_ref().map(|a| gitio::read_head(&a.join("HEAD")));
    let pristine = single
        .as_ref()
        .map(|a| admin::pristine(a, &planned.register.manifest));
    let link = single
        .as_ref()
        .filter(|_| target == Target::Ours)
        .map(|a| admin::linked(planned.target, a));
    let in_use = planned
        .branch
        .map(|b| admin::branch_in_use(planned.common, b, single.as_deref()));
    Evidence {
        phase: phase.to_string(),
        private,
        staging,
        sentinel,
        staged_tree,
        target,
        branch,
        branch_lock,
        admins,
        head,
        pristine,
        link,
        in_use,
    }
}
