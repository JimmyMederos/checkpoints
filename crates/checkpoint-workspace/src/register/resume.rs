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

/// `--continue`.
pub(crate) fn next(ev: &Evidence, p: &Planned<'_>) -> Next {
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
            CREATE_INTENT | RESTORE_STAGED => Next::Restart,
            PHASE_BRANCHING => {
                if !ev.private || !ev.staged_tree {
                    return Next::Restart;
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
                    Some(admin) if ev.staged_tree => Next::Adopt(admin.clone()),
                    Some(_) => Next::Restart,
                    None if ev.private && ev.staged_tree => Next::Publish,
                    None => Next::Restart,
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
    if ev.staged_tree {
        return if ev.target == Target::Absent {
            Next::Place(admin)
        } else {
            Next::Stop(Stop::PlacingBlocked)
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
    match ev.link.as_ref() {
        Some(Answer::Yes(true)) => {}
        Some(Answer::Unknown(why)) => return Next::Stop(Stop::Unanswered(why.clone())),
        _ => {
            return Next::NotOurs(format!(
                "{}'s .git and the registration {} no longer name each other",
                p.target.display(),
                admin.display()
            ))
        }
    }
    match ev.head.as_ref() {
        Some(Answer::Yes(head)) if p.head.is(head) => {}
        Some(Answer::Unknown(why)) => return Next::Stop(Stop::Unanswered(why.clone())),
        Some(Answer::Yes(head)) => {
            return Next::NotOurs(format!(
                "its HEAD moved since: it is {}, this run made {}",
                head.describe(),
                planned_head(p)
            ))
        }
        _ => return Next::NotOurs("its registration has no HEAD".to_string()),
    }
    if let Err(next) = branch_still_planned(ev, p) {
        return next;
    }
    Next::Finish(admin)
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

/// `--abandon`.
pub(crate) fn abandon(ev: &Evidence, p: &Planned<'_>) -> Abandon {
    let mut out = Abandon::default();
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
        let pristine = matches!(admin::pristine_of(ev, admin, p), Answer::Yes(true));
        if !public && pristine && ev.target == Target::Absent && out.unpublish.is_none() {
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
