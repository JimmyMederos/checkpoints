//! The state table (design section 4, as amended by R2.1–R2.4 and R3.1):
//! the only place that decides what a resumed `ws new` (either path) or `ws
//! restore` does, from the record's phase and the evidence. The verbs carry
//! the decision out; the text names only `ckpt` commands.

use std::path::{Path, PathBuf};

use super::evidence::{Evidence, Planned, Target};
use super::gitio::Answer;
use crate::registry::{CREATE_INTENT, PHASE_BRANCHING, PHASE_REGISTERING, RESTORE_STAGED};

/// Why a resume stops with everything kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Stop {
    /// git did not answer a question the decision needs (finding 6).
    Unanswered(String),
    /// A git ref lock on the branch this run was creating (H166).
    BranchLocked(PathBuf),
    /// Another worktree has the branch checked out (R2.3).
    BranchInUse(PathBuf),
    /// The tree being placed is still in staging and the target is taken.
    PlacingBlocked,
}

/// What `--continue` (a restore's rerun) does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Next {
    /// Nothing may have been public: everything private (and a pristine
    /// published admin directory) is taken back and built again; a branch
    /// this run made is kept and taken up.
    Restart,
    /// Step 3 again (P and S whole, the branch not made).
    Branch,
    /// Steps 4–5 (P whole, not published).
    Publish,
    /// The published admin directory found by its lock: the record and the
    /// private gitfile take its id (R2.4), then the tree is placed.
    Adopt(PathBuf),
    /// The tree is renamed to the target (it may have been public: no file
    /// of it is rewritten).
    Place(PathBuf),
    /// The tree is placed and every link is proven: steps 8–10.
    Finish(PathBuf),
    Stop(Stop),
    /// Not this run's to finish; why. Only `--abandon` is named.
    NotOurs(String),
}

fn unanswered<T>(answer: &Answer<T>) -> Option<Stop> {
    answer
        .unknown()
        .map(|why| Stop::Unanswered(why.to_string()))
}

/// The branch checks every resume after step 3 makes (R2.3): at the
/// planned commit, and checked out nowhere else.
fn branch_still_planned(ev: &Evidence, p: &Planned<'_>) -> Result<(), Next> {
    let Some(branch) = p.branch else {
        return Ok(());
    };
    match ev.branch.as_ref().expect("a planned branch is looked up") {
        Answer::Unknown(why) => return Err(Next::Stop(Stop::Unanswered(why.clone()))),
        Answer::Yes(tip) if tip == p.commit => {}
        Answer::Yes(tip) => {
            return Err(Next::NotOurs(format!(
                "its HEAD moved since: branch {branch} is at {}, not at {}, the commit this run \
                 planned (someone worked in it, or moved the branch): it is not this run's plan \
                 any more",
                short(tip),
                short(p.commit)
            )))
        }
        Answer::No => {
            return Err(Next::NotOurs(format!(
                "branch {branch}, which this run's registration names, no longer exists"
            )))
        }
    }
    match ev.in_use.as_ref().expect("a planned branch is looked up") {
        Answer::Unknown(why) => Err(Next::Stop(Stop::Unanswered(why.clone()))),
        Answer::Yes(Some(other)) => Err(Next::Stop(Stop::BranchInUse(other.clone()))),
        _ => Ok(()),
    }
}

fn short(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

/// The first Unknown in the evidence, if any (a file-system look that
/// failed counts).
fn any_unknown(ev: &Evidence) -> Option<String> {
    let mut all: Vec<Option<&str>> = vec![ev.io.as_deref(), ev.admins.unknown()];
    all.push(ev.branch.as_ref().and_then(Answer::unknown));
    all.push(ev.branch_lock.as_ref().and_then(Answer::unknown));
    all.push(ev.head.as_ref().and_then(Answer::unknown));
    all.push(ev.pristine.as_ref().and_then(Answer::unknown));
    all.push(ev.link.as_ref().and_then(Answer::unknown));
    all.push(ev.in_use.as_ref().and_then(Answer::unknown));
    all.push(ev.staged_link.as_ref().and_then(Answer::unknown));
    all.push(ev.names_target.as_ref().and_then(Answer::unknown));
    all.push(ev.commit.unknown());
    all.into_iter().flatten().next().map(str::to_string)
}

/// The registration's HEAD is the planned one (read from A, as a file).
fn head_planned(ev: &Evidence, p: &Planned<'_>) -> Result<(), Next> {
    match ev.head.as_ref() {
        Some(Answer::Yes(head)) if p.head.is(head) => Ok(()),
        Some(Answer::Unknown(why)) => Err(Next::Stop(Stop::Unanswered(why.clone()))),
        Some(Answer::Yes(head)) => Err(Next::NotOurs(format!(
            "its HEAD moved since: it is {}, this run made {}",
            head.describe(),
            planned_head(p)
        ))),
        _ => Err(Next::NotOurs("its registration has no HEAD".to_string())),
    }
}

/// The planned commit is readable (R3.3: only `commit_present`'s Yes is an
/// answer; a raw HEAD naming the id proves nothing about the object).
fn commit_readable(ev: &Evidence) -> Result<(), Next> {
    match &ev.commit {
        Answer::Yes(()) => Ok(()),
        Answer::Unknown(why) => Err(Next::Stop(Stop::Unanswered(why.clone()))),
        Answer::No => Err(Next::Stop(Stop::Unanswered(
            "git did not say whether the planned commit is there".to_string(),
        ))),
    }
}

/// A link answer that must be Yes(true); `what` names the two ends.
fn linked(answer: Option<&Answer<bool>>, what: String) -> Result<(), Next> {
    match answer {
        Some(Answer::Yes(true)) => Ok(()),
        Some(Answer::Unknown(why)) => Err(Next::Stop(Stop::Unanswered(why.clone()))),
        _ => Err(Next::NotOurs(what)),
    }
}

/// Restart (nothing may have been public): never over an Unknown fact, and
/// a published registration is taken back only while it is pristine
/// (R2.1); one changed since is not this run's to rebuild over.
fn restart(ev: &Evidence, found: &[PathBuf]) -> Next {
    if let Some(why) = any_unknown(ev) {
        return Next::Stop(Stop::Unanswered(why));
    }
    if let Some(admin) = found.first() {
        if ev.pristine != Some(Answer::Yes(true)) {
            return Next::NotOurs(format!(
                "the worktree registration {} this run published has been used or changed since \
                 (H165)",
                admin.display()
            ));
        }
    }
    Next::Restart
}

/// `--continue`. Every transition to ready goes through `Finish`, and only
/// this returns it: after a placement (or an adoption) the caller asks
/// again, and must get `Finish` (finding 1 of the implementation review).
pub(crate) fn next(ev: &Evidence, p: &Planned<'_>) -> Next {
    if let Some(why) = &ev.io {
        return Next::Stop(Stop::Unanswered(why.clone()));
    }
    if let Some(stop) = unanswered(&ev.admins) {
        return Next::Stop(stop);
    }
    let found = match &ev.admins {
        Answer::Yes(found) => found.clone(),
        _ => Vec::new(),
    };
    if found.len() > 1 {
        return Next::Stop(Stop::Unanswered(format!(
            "more than one worktree registration carries this run's lock: {}",
            found
                .iter()
                .map(|a| a.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    if !ev.may_have_been_public() {
        if ev.target != Target::Absent {
            return Next::NotOurs(format!(
                "{} is there, and this run never placed a tree there",
                p.target.display()
            ));
        }
        return match ev.phase.as_str() {
            CREATE_INTENT | RESTORE_STAGED => restart(ev, &found),
            PHASE_BRANCHING => {
                if !ev.private || !ev.staged_tree {
                    return restart(ev, &found);
                }
                match ev.branch.as_ref() {
                    None => Next::Publish,
                    Some(Answer::Unknown(why)) => Next::Stop(Stop::Unanswered(why.clone())),
                    Some(Answer::Yes(_)) => match branch_still_planned(ev, p) {
                        Err(next) => next,
                        Ok(()) => Next::Publish,
                    },
                    Some(Answer::No) => match ev.branch_lock.as_ref() {
                        Some(Answer::Unknown(why)) => Next::Stop(Stop::Unanswered(why.clone())),
                        Some(Answer::Yes(lock)) => Next::Stop(Stop::BranchLocked(lock.clone())),
                        _ => Next::Branch,
                    },
                }
            }
            PHASE_REGISTERING => {
                if let Err(next) = branch_still_planned(ev, p) {
                    return next;
                }
                match found.first() {
                    // A published registration found by its lock is taken
                    // up only as published: it names the target, its HEAD
                    // is the planned one, the commit is readable.
                    Some(admin) if ev.staged_tree => {
                        let checks = linked(
                            ev.names_target.as_ref(),
                            format!(
                                "the registration {} no longer names {}",
                                admin.display(),
                                p.target.display()
                            ),
                        )
                        .and_then(|()| head_planned(ev, p))
                        .and_then(|()| commit_readable(ev));
                        match checks {
                            Ok(()) => Next::Adopt(admin.clone()),
                            Err(next) => next,
                        }
                    }
                    Some(_) => restart(ev, &found),
                    None if ev.private && ev.staged_tree => Next::Publish,
                    None => restart(ev, &found),
                }
            }
            // A phase this table does not know (a record of an older ckpt):
            // nothing can be proven of it.
            other => Next::NotOurs(format!(
                "the interrupted run is in a state this ckpt does not resume ({other})"
            )),
        };
    }
    // The tree may have been public (R3.1): nothing is deleted, rebuilt or
    // rewritten; only the existing links are checked, and a tree moves only
    // by the placement rename.
    let Some(admin) = found.first().cloned() else {
        return Next::NotOurs(
            "the worktree registration this run published is gone (it carries no lock of this \
             run any more)"
                .to_string(),
        );
    };
    let proven = |link: Option<&Answer<bool>>, tree: &Path| {
        linked(
            link,
            format!(
                "{}'s .git and the registration {} no longer name each other",
                tree.display(),
                admin.display()
            ),
        )
        .and_then(|()| head_planned(ev, p))
        .and_then(|()| branch_still_planned(ev, p))
        .and_then(|()| commit_readable(ev))
    };
    if ev.staged_tree {
        if ev.target != Target::Absent {
            return Next::Stop(Stop::PlacingBlocked);
        }
        // Validated before it is placed, without rewriting anything.
        return match proven(ev.staged_link.as_ref(), &p.staging.join("tree")) {
            Ok(()) => Next::Place(admin),
            Err(next) => next,
        };
    }
    match ev.target {
        Target::Absent => {
            return Next::NotOurs(format!(
                "{} is gone (removed or moved since the run placed it)",
                p.target.display()
            ))
        }
        Target::Other => {
            return Next::NotOurs(format!(
                "{} no longer carries this run's marker",
                p.target.display()
            ))
        }
        Target::Ours => {}
    }
    match proven(ev.link.as_ref(), p.target) {
        Ok(()) => Next::Finish(admin),
        Err(next) => next,
    }
}

fn planned_head(p: &Planned<'_>) -> String {
    match p.branch {
        Some(b) => format!("refs/heads/{b} at {}", short(p.commit)),
        None => format!("detached at {}", short(p.commit)),
    }
}

/// What `--abandon` does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Abandon {
    /// git did not answer: abandon refuses, everything kept.
    pub stop: Option<String>,
    pub remove_private: bool,
    pub remove_staging: bool,
    /// A pristine published admin directory taken back (R2.1).
    pub unpublish: Option<PathBuf>,
    /// Admin directories whose lock (this run's) is removed; they stay.
    pub release: Vec<PathBuf>,
    /// The staged tree renamed to the free target (it may have been public).
    pub place_staged: bool,
    /// Words for what is left.
    pub describe: Vec<String>,
}

/// `--abandon`. What it does is either private or non-destructive, so not
/// every question must be answered, and each Unknown is handled here by
/// name, never ignored:
/// - a failed file-system look, and an unanswered lock scan (which locks
///   are ours), stop: everything kept;
/// - an Unknown pristine answer only forbids taking A back (deleting it):
///   A stays, and ckpt's own exact lock is still removed from it, which is
///   non-destructive; the text says the answer was missing;
/// - an Unknown branch, ref-lock, HEAD, link, in-use or commit answer is
///   not needed: the branch, A's files and the tree are never touched by
///   `--abandon`; the text names an unanswered branch question;
/// - P, and S while nothing may have been public, are ckpt's private
///   directories and are removed without asking git anything.
pub(crate) fn abandon(ev: &Evidence, p: &Planned<'_>) -> Abandon {
    let mut out = Abandon::default();
    if let Some(why) = &ev.io {
        out.stop = Some(why.clone());
        return out;
    }
    if let Some(Stop::Unanswered(why)) = unanswered(&ev.admins) {
        out.stop = Some(why);
        return out;
    }
    let found = match &ev.admins {
        Answer::Yes(found) => found.clone(),
        _ => Vec::new(),
    };
    let public = ev.may_have_been_public();
    out.remove_private = ev.private;
    for admin in &found {
        let pristine = admin::pristine_of(ev, admin, p);
        if let Answer::Unknown(why) = &pristine {
            out.describe.push(format!(
                "ckpt could not read the worktree registration {} to tell whether it is still \
                 what this run published ({why}), so it did not take it back",
                admin.display()
            ));
        }
        if !public
            && pristine == Answer::Yes(true)
            && ev.target == Target::Absent
            && out.unpublish.is_none()
        {
            out.unpublish = Some(admin.clone());
        } else {
            out.release.push(admin.clone());
            out.describe.push(format!(
                "the worktree registration {} (naming {}) was made by this run; ckpt removed its \
                 own lock from it and left it registered: whether to keep or drop it is yours to \
                 decide",
                admin.display(),
                p.target.display()
            ));
        }
    }
    if public {
        if ev.staged_tree {
            if ev.target == Target::Absent {
                out.place_staged = true;
            } else {
                out.describe.push(format!(
                    "the tree this run was placing is kept in {}, and {} is kept as it is",
                    p.staging.join("tree").display(),
                    p.target.display()
                ));
            }
        }
    } else {
        out.remove_staging = ev.staging;
    }
    if let (Some(branch), Some(Answer::Yes(tip))) = (p.branch, ev.branch.as_ref()) {
        if p.new_branch && ev.phase != CREATE_INTENT && tip == p.commit {
            out.describe.push(format!(
                "branch {branch}, at {}, was made by this run and is kept",
                short(tip)
            ));
        }
    }
    if let (Some(branch), Some(Answer::Unknown(why))) = (p.branch, ev.branch.as_ref()) {
        out.describe.push(format!(
            "ckpt could not ask git where branch {branch} is ({why}); it was left as it is"
        ));
    }
    if let (Some(branch), Some(Answer::Yes(lock))) = (p.branch, ev.branch_lock.as_ref()) {
        out.describe.push(format!(
            "a git lock on branch {branch} is in the way ({}): a `git update-ref` that stopped \
             part way leaves one, and so does a git working there now; nothing proves whose it \
             is, so ckpt left it",
            lock.display()
        ));
    }
    out
}

mod admin {
    use super::*;

    /// The pristine answer for `admin` when it is the single one gathered.
    pub(super) fn pristine_of(ev: &Evidence, admin: &Path, p: &Planned<'_>) -> Answer<bool> {
        if ev.admin() == Some(admin) {
            if let Some(answer) = &ev.pristine {
                return answer.clone();
            }
        }
        crate::register::admin::pristine(admin, &p.register.manifest)
    }
}
