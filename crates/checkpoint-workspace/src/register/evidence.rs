//! What a resume finds (design section 4), read-only: facts, with git's
//! Unknown kept explicit, never a verdict.

use std::path::{Path, PathBuf};

use super::admin::{self, HeadSpec};
use super::gitio::{self, Answer, Head};
use crate::registry::{RegisterInfo, CREATE_DONE, PHASE_PLACED, PHASE_PLACING};
use crate::staging;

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
    /// S/tree was written without a barrier in another boot than this one
    /// (the record says so: [`crate::registry::CreateInfo::tree_possibly_torn`]),
    /// so a power loss may have torn it: while nothing was public it is
    /// built again, never taken up (H168). `gather` leaves it false; the
    /// verb sets it from its record.
    pub staged_torn: bool,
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
    /// Of the one found, with the tree still in staging (S/tree): its
    /// gitfile names A and A's `gitdir` names `<target>/.git` (read only:
    /// a tree that may have been public is never rewritten).
    pub staged_link: Option<Answer<bool>>,
    /// Of the one found: its `gitdir` names `<target>/.git`.
    pub names_target: Option<Answer<bool>>,
    /// Is the planned commit readable (R3.3: `commit_present`, whose only
    /// answers are Yes and Unknown)?
    pub commit: Answer<()>,
    /// Registrations of others that could not be read ([`admin::find_own`]):
    /// told, never decided on.
    pub unread: Vec<PathBuf>,
    /// The first file-system look that failed (not "not there": a stat or
    /// a listing that errored). Every decision stops on it.
    pub io: Option<String>,
    /// The same for S and what is in it. A verb that leaves S alone anyway
    /// can let go of the operation all the same.
    pub staging_io: Option<String>,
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

    /// `--abandon` leaves S as it is, because it is not ckpt's to use any more
    /// ([`staging::lost`]): a look at it that failed then stops nothing. It can
    /// hold the mark that a tree may have been public, so it counts as one that
    /// does, and no registration that such a tree needs is taken back.
    pub(crate) fn leave_staging(&mut self) {
        if self.staging_io.take().is_some() {
            self.sentinel = true;
            self.staged_tree = false;
        }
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

/// Is `path` there? An error other than "not there" ([`staging::is_gone`]) is
/// kept in `io` and answers false (the decision stops on `io` before reading
/// this).
fn exists(path: &Path, io: &mut Option<String>) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(e) if staging::is_gone(&e) => false,
        Err(e) => {
            io.get_or_insert(format!("{} cannot be looked at ({e})", path.display()));
            false
        }
    }
}

/// Gather the facts. `target` says what stands at the target (the caller
/// knows its marker or identity rules).
pub(crate) fn gather(planned: &Planned<'_>, phase: &str, target: Target) -> Evidence {
    let mut io = None;
    // A repository that was moved or deleted has no registration to ask for.
    let there = !admin::is_gone(planned.common);
    let private = there && exists(Path::new(&planned.register.private), &mut io);
    // A link or a file in its place is not S, and is not looked into.
    let mut staging_io = None;
    let staging = exists(planned.staging, &mut staging_io)
        && std::fs::symlink_metadata(planned.staging).is_ok_and(|m| m.is_dir());
    let sentinel = staging && exists(&planned.staging.join(SENTINEL), &mut staging_io);
    let staged_tree = staging && exists(&planned.staging.join("tree"), &mut staging_io);
    let branch = planned.branch.map(|b| gitio::branch_tip(planned.common, b));
    let branch_lock = planned
        .branch
        .filter(|_| planned.new_branch)
        .map(|b| gitio::branch_lock(planned.common, b));
    let (admins, unread) = if there {
        admin::find_own(planned.common, &planned.register.wid, planned.lock)
    } else {
        (Answer::Yes(Vec::new()), Vec::new())
    };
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
    let staged_link = single
        .as_ref()
        .filter(|_| staged_tree)
        .map(|a| admin::linked_at(&planned.staging.join("tree"), a, planned.target));
    let names_target = single
        .as_ref()
        .map(|a| admin::names_target(a, planned.target));
    let commit = gitio::commit_present(planned.common, planned.commit);
    Evidence {
        phase: phase.to_string(),
        private,
        staging,
        sentinel,
        staged_tree,
        staged_torn: false,
        target,
        branch,
        branch_lock,
        admins,
        head,
        pristine,
        link,
        in_use,
        staged_link,
        names_target,
        commit,
        unread,
        io,
        staging_io,
    }
}
