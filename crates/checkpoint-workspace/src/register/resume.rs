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
    let mut all: Vec<Option<&str>> = vec![
        ev.io.as_deref(),
        ev.staging_io.as_deref(),
        ev.admins.unknown(),
    ];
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

/// Restart (nothing may have been public; `next` has already stopped on
/// any Unknown): a published registration is taken back only while it is
/// pristine (R2.1); one changed since is not this run's to rebuild over.
fn restart(ev: &Evidence, found: &[PathBuf]) -> Next {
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
///
/// Every answer of `--continue` changes something (a branch made, a
/// registration published, adopted or taken back, a tree placed or made
/// ready), so git must have answered every question first, the planned
/// commit's readability included (design section 4: Unknown stops, with
/// everything kept; finding 1 of the implementation re-review).
pub(crate) fn next(ev: &Evidence, p: &Planned<'_>) -> Next {
    if let Some(why) = any_unknown(ev) {
        return Next::Stop(Stop::Unanswered(why));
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
                if !ev.private || !ev.staged_tree || ev.staged_torn {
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
                    Some(admin) if ev.staged_tree && !ev.staged_torn => {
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
                    None if ev.private && ev.staged_tree && !ev.staged_torn => Next::Publish,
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
    /// A branch at the planned commit that is kept, in words.
    pub branch: Option<String>,
    /// Words for what is left.
    pub describe: Vec<String>,
}

/// `--abandon`. What it does is either private or non-destructive, so not
/// every question must be answered, and each Unknown is handled here by
/// name, never ignored:
/// - a failed file-system look, and an unanswered lock scan (which locks
///   are ours), stop: everything kept (a look at S or P that failed only where
///   the verb did not take it out: `staging_io`, `io`);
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
    if let Some(why) = ev.io.as_ref().or(ev.staging_io.as_ref()) {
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
    for other in &ev.unread {
        out.describe.push(format!(
            "the worktree registration {} could not be read, so ckpt cannot say whether it \
             carries a lock of this run; it was left as it is",
            other.display()
        ));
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
            out.branch = Some(format!(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::register::admin::HeadSpec;
    use crate::registry::RegisterInfo;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn register() -> RegisterInfo {
        RegisterInfo {
            private: "/c/ckpt-staging/.ckpt-wsnew-w-op".to_string(),
            wid: "w".to_string(),
            manifest: Vec::new(),
        }
    }

    fn planned<'a>(register: &'a RegisterInfo, branch: Option<&'a str>) -> Planned<'a> {
        Planned {
            common: Path::new("/c"),
            target: Path::new("/t/w"),
            staging: Path::new("/t/.ckpt-staging-w"),
            lock: "ckpt nonce",
            commit: COMMIT,
            head: match branch {
                Some(b) => HeadSpec::Branch(b.to_string()),
                None => HeadSpec::Detached(COMMIT.to_string()),
            },
            branch,
            new_branch: branch.is_some(),
            register,
        }
    }

    /// P and S whole, nothing published, nothing placed.
    fn evidence(phase: &str, branch: bool, commit: Answer<()>) -> Evidence {
        Evidence {
            phase: phase.to_string(),
            private: true,
            staging: true,
            sentinel: false,
            staged_tree: true,
            staged_torn: false,
            target: Target::Absent,
            branch: branch.then_some(Answer::No),
            branch_lock: branch.then_some(Answer::No),
            admins: Answer::Yes(Vec::new()),
            head: None,
            pristine: None,
            link: None,
            in_use: branch.then_some(Answer::Yes(None)),
            staged_link: None,
            names_target: None,
            commit,
            unread: Vec::new(),
            io: None,
            staging_io: None,
        }
    }

    fn unknown() -> Answer<()> {
        Answer::Unknown("git could not read the object store".to_string())
    }

    fn stops(next: &Next) -> bool {
        matches!(next, Next::Stop(Stop::Unanswered(why)) if why.contains("object store"))
    }

    /// Finding 1 of the implementation re-review: a continuation that makes
    /// the branch or publishes the registration stops first when git did
    /// not say whether the planned commit is readable.
    #[test]
    fn branching_and_registering_stop_on_an_unanswered_commit_query() {
        let reg = register();
        let named = planned(&reg, Some("feature"));
        let detached = planned(&reg, None);
        let cases = [
            (PHASE_BRANCHING, &named, true, Next::Branch),
            (PHASE_BRANCHING, &detached, false, Next::Publish),
            (PHASE_REGISTERING, &detached, false, Next::Publish),
        ];
        for (phase, p, branch, healthy) in cases {
            let ev = evidence(phase, branch, unknown());
            let got = next(&ev, p);
            assert!(stops(&got), "{phase} (branch {branch}): {got:?}");
            let ev = evidence(phase, branch, Answer::Yes(()));
            assert_eq!(next(&ev, p), healthy, "{phase} (branch {branch})");
        }
    }

    /// The same for the registering phase with the branch made: the branch
    /// is at the planned commit, but the commit's readability is unanswered.
    #[test]
    fn registering_with_its_branch_stops_on_an_unanswered_commit_query() {
        let reg = register();
        let p = planned(&reg, Some("feature"));
        let mut ev = evidence(PHASE_REGISTERING, true, unknown());
        ev.branch = Some(Answer::Yes(COMMIT.to_string()));
        assert!(stops(&next(&ev, &p)), "{:?}", next(&ev, &p));
        ev.commit = Answer::Yes(());
        assert_eq!(next(&ev, &p), Next::Publish);
    }
    /// H168: a staged tree written without a barrier in an earlier boot is
    /// never taken up while nothing was public: every phase that would
    /// publish or place it builds it again instead (a pristine published
    /// registration is taken back first; a used one is not this run's).
    /// Once it may have been public it is placed, never rebuilt.
    #[test]
    fn a_staged_tree_from_another_boot_is_built_again_before_it_is_public() {
        let reg = register();
        let named = planned(&reg, Some("feature"));
        let detached = planned(&reg, None);
        for (phase, p, branch) in [
            (PHASE_BRANCHING, &named, true),
            (PHASE_BRANCHING, &detached, false),
            (PHASE_REGISTERING, &detached, false),
        ] {
            let mut ev = evidence(phase, branch, Answer::Yes(()));
            assert_ne!(next(&ev, p), Next::Restart, "{phase}: the control");
            ev.staged_torn = true;
            assert_eq!(next(&ev, p), Next::Restart, "{phase} (branch {branch})");
        }
        let admin = PathBuf::from("/c/worktrees/w");
        let head = crate::register::gitio::Head::Detached(COMMIT.to_string());
        let mut ev = evidence(PHASE_REGISTERING, false, Answer::Yes(()));
        ev.admins = Answer::Yes(vec![admin.clone()]);
        ev.names_target = Some(Answer::Yes(true));
        ev.head = Some(Answer::Yes(head.clone()));
        ev.pristine = Some(Answer::Yes(true));
        assert_eq!(next(&ev, &detached), Next::Adopt(admin.clone()), "control");
        ev.staged_torn = true;
        assert_eq!(next(&ev, &detached), Next::Restart);
        ev.pristine = Some(Answer::Yes(false));
        assert!(matches!(next(&ev, &detached), Next::NotOurs(_)));
        let mut ev = evidence(crate::registry::PHASE_PLACING, false, Answer::Yes(()));
        ev.sentinel = true;
        ev.staged_torn = true;
        ev.admins = Answer::Yes(vec![admin.clone()]);
        ev.head = Some(Answer::Yes(head));
        ev.staged_link = Some(Answer::Yes(true));
        ev.names_target = Some(Answer::Yes(true));
        ev.pristine = Some(Answer::Yes(true));
        assert_eq!(next(&ev, &detached), Next::Place(admin));
    }

    /// The third implementation check's liveness pair: a tree that may have
    /// been public, every link proven, but A's bytes unreadable (pristine
    /// Unknown). `--continue` stops (every Unknown does); `--abandon` still
    /// lets go: it removes only its own lock from A, keeps A and the tree,
    /// and says the answer was missing.
    #[test]
    fn a_public_run_with_pristine_unknown_stops_and_abandon_releases_only_its_lock() {
        let reg = register();
        let p = planned(&reg, Some("feature"));
        let admin = PathBuf::from("/c/worktrees/w");
        let mut ev = evidence(crate::registry::PHASE_PLACED, true, Answer::Yes(()));
        ev.private = false;
        ev.staging = false;
        ev.staged_tree = false;
        ev.target = Target::Ours;
        ev.branch = Some(Answer::Yes(COMMIT.to_string()));
        ev.admins = Answer::Yes(vec![admin.clone()]);
        ev.head = Some(Answer::Yes(crate::register::gitio::Head::Branch(
            "refs/heads/feature".to_string(),
        )));
        ev.link = Some(Answer::Yes(true));
        ev.names_target = Some(Answer::Yes(true));
        ev.pristine = Some(Answer::Yes(false));
        assert_eq!(
            next(&ev, &p),
            Next::Finish(admin.clone()),
            "the healthy control"
        );
        ev.pristine = Some(Answer::Unknown("A's index cannot be read".to_string()));
        assert!(
            matches!(next(&ev, &p), Next::Stop(Stop::Unanswered(ref why)) if why.contains("index")),
            "{:?}",
            next(&ev, &p)
        );
        let out = abandon(&ev, &p);
        assert_eq!(out.stop, None);
        assert_eq!(out.unpublish, None, "A is never taken back");
        assert_eq!(out.release, vec![admin]);
        assert!(!out.remove_private && !out.remove_staging && !out.place_staged);
        assert!(
            out.describe.iter().any(|d| d.contains("could not read")),
            "{:?}",
            out.describe
        );
    }
}
