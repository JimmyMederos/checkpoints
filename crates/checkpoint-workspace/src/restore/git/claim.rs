//! The one ownership rule for resuming an attach, shared by `ws new` (both
//! paths) and `ws restore`, and the one way to let go of what a run made
//! in git (review round 8).
//!
//! A tree is the run's if and only if its registration carries the run's
//! lock (`ckpt <nonce>`, which only that run writes, and which stays on
//! until the record says `ready`), HEAD, the ref and the commit are the
//! planned ones, and nothing at the target is a `.git` other than that
//! registration. Anything else is not the run's: it is never finished,
//! and ckpt never touches it. Letting go only removes the run's own lock,
//! points the run's own registration at its tree, and names (never runs)
//! the guarded removal of a registration left in ckpt's own scratch.

use std::path::Path;

use super::registrations::*;
use super::{run, run_writing};

/// What a resumed run claims.
pub(crate) struct Claim<'a> {
    pub common: &'a Path,
    pub target: &'a Path,
    /// `<scratch>/<tree name>`, where the fast attach registers before the
    /// `.git` moves in; `None` when the registration is made at the target.
    pub scratch_tree: Option<&'a Path>,
    /// The run's lock reason, `ckpt <nonce>`.
    pub reason: &'a str,
    pub head: &'a str,
    pub branch: Option<&'a str>,
}

/// The verdict on what git holds of the target.
pub(crate) enum Verdict {
    /// git holds nothing of it and no registration carries the run's lock:
    /// nothing to judge (the attach has not begun).
    Nothing,
    /// The run's own registration, at the planned ref and commit, with no
    /// other `.git` at the target. `true`: it is still in the scratch.
    Ours(bool),
    /// Not the run's, and why.
    NotOurs(String),
}

/// The one rule (module docs).
pub(crate) fn verdict(c: &Claim<'_>) -> Verdict {
    let target = c.target.display();
    // A symbolic link where the tree was placed is not the tree, whatever
    // it points at (the tree moved and a link left in its place): nothing
    // through it is taken for the run's (H160).
    if std::fs::symlink_metadata(c.target).is_ok_and(|m| m.file_type().is_symlink()) {
        return Verdict::NotOurs(format!(
            "{target} is a symbolic link{}, not the tree this run placed",
            std::fs::read_link(c.target)
                .map(|to| format!(" (to {})", to.display()))
                .unwrap_or_default()
        ));
    }
    let dotgit = c.target.join(".git");
    let at_target = registration_of(&dotgit, c.common);
    if at_target.is_none() && std::fs::symlink_metadata(&dotgit).is_ok() {
        return Verdict::NotOurs(format!(
            "{target} holds a .git that is not a worktree registration of {} (a `git init` in it, \
             say)",
            c.common.display()
        ));
    }
    let in_scratch = c
        .scratch_tree
        .filter(|_| at_target.is_none())
        .and_then(|s| registration_of(&s.join(".git"), c.common).map(|a| (a, s)));
    let (admin, tree, scratch) = match (at_target, in_scratch) {
        (Some(admin), _) => (admin, c.target, false),
        (None, Some((admin, s))) => (admin, s, true),
        (None, None) => {
            return match locked_by(c.common, c.reason).first() {
                Some(reg) => Verdict::NotOurs(format!(
                    "the worktree registration this run made is not at {target} any more (git \
                     has it at {})",
                    reg.tree.display()
                )),
                None => Verdict::Nothing,
            };
        }
    };
    if !locked_with(&admin, c.reason) {
        return Verdict::NotOurs(format!(
            "the worktree registration {} ({}) does not carry this run's lock, so nothing proves \
             it is the one this run made",
            admin.display(),
            if scratch {
                format!("in {}", tree.display())
            } else {
                format!("{target}'s .git names it")
            }
        ));
    }
    let text = |out: Vec<u8>| String::from_utf8_lossy(&out).trim().to_string();
    let symbolic = run(tree, &["symbolic-ref", "--quiet", "HEAD"])
        .ok()
        .map(text);
    let head = run(tree, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .ok()
        .map(text);
    let want = c.branch.map(|b| format!("refs/heads/{b}"));
    if symbolic != want || head.as_deref() != Some(c.head) {
        let short = |s: &str| s.get(..12).unwrap_or(s).to_string();
        return Verdict::NotOurs(format!(
            "{} is the worktree this run registered, but its HEAD moved since: it is {} at {}, \
             this run made {} at {} (someone worked in it)",
            tree.display(),
            symbolic.as_deref().unwrap_or("detached"),
            head.as_deref().map_or("no commit".to_string(), short),
            want.as_deref().unwrap_or("a detached HEAD"),
            short(c.head)
        ));
    }
    Verdict::Ours(scratch)
}

/// Let go of what the run made in git: its registration at the target,
/// when it still names the scratch, is pointed at the tree (and checked to
/// be the same registration after); every lock carrying the run's reason is
/// removed by admin directory. Nothing else is touched, and no shell
/// command is printed for anything (review round 9: delete, don't patch):
/// what is left is described in words. What was done and what is left,
/// and `rm -- <admin>/locked` for this run's exact lock where ckpt could
/// not remove it.
pub(crate) fn release_git(c: &Claim<'_>) -> (Vec<String>, Vec<String>) {
    let mut done = Vec::new();
    let mut commands = Vec::new();
    let dotgit = c.target.join(".git");
    let canon = |p: &Path| std::fs::canonicalize(p).ok();
    if let Some(admin) = registration_of(&dotgit, c.common).filter(|a| locked_with(a, c.reason)) {
        if dangling(&admin, &dotgit) {
            let t = c.target.to_string_lossy().into_owned();
            let repaired = run_writing(c.common, &["worktree", "repair", &t]).is_ok();
            let after = registration_of(&dotgit, c.common);
            let same = after.as_deref().and_then(canon) == canon(&admin);
            if !repaired || !same || dangling(&admin, &dotgit) {
                done.push(format!(
                    "the worktree registration this run made ({}) still names the scratch it \
                     was made in{}; git lists such a registration as prunable. ckpt left it as \
                     it is: it is yours to keep or change",
                    admin.display(),
                    if same {
                        String::new()
                    } else {
                        format!(
                            ", and after `git worktree repair` {}'s .git names {}",
                            c.target.display(),
                            after.map_or("nothing".to_string(), |a| a.display().to_string())
                        )
                    }
                ));
            }
        }
    }
    for reg in locked_by(c.common, c.reason) {
        let gone = std::fs::symlink_metadata(&reg.tree).is_err();
        let what = format!(
            "the worktree registration {} (naming {}{}) was made by this run",
            reg.admin.display(),
            reg.tree.display(),
            if gone { ", which is not there" } else { "" }
        );
        match unlock_admin(&reg.admin, c.reason) {
            Ok(_) => done.push(format!(
                "{what}; ckpt removed its own lock from it and left it registered: whether to \
                 keep or drop it is yours to decide"
            )),
            Err(e) => {
                done.push(format!(
                    "{what}; ckpt could not remove its own lock from it ({e}) and left it \
                     registered: whether to keep or drop it is yours to decide"
                ));
                commands.push(unlock_command(&reg.admin));
            }
        }
    }
    (done, commands)
}

/// `ckpt <nonce>` left on the registration of a READY workspace's tree (a
/// run stopped between its ready record and its unlock), found through the
/// recorded repository (`registration_of`: a regular `.git` file of bounded
/// size, never a symlink or a FIFO, its registration under `<common>`'s
/// `worktrees/`). When the tree no longer leads to it (deleted, moved, its
/// `.git` removed or replaced since), it is found by its exact reason: the
/// nonce is this workspace's alone, so no other registration carries it.
/// `None`: no such lock.
pub(crate) fn ready_lock(tree: &Path, common: &Path, nonce: &str) -> Option<std::path::PathBuf> {
    let reason = format!("ckpt {nonce}");
    if let Some(admin) = registration_of(&tree.join(".git"), common) {
        if locked_with(&admin, &reason) {
            return Some(admin);
        }
    }
    locked_by(common, &reason)
        .into_iter()
        .next()
        .map(|reg| reg.admin)
}

/// The repository a ckpt-made workspace's record names: `ws new`'s
/// `create.common_dir`, or the reclaim a restore undid.
pub(crate) fn recorded_common(record: &crate::registry::Record) -> Option<std::path::PathBuf> {
    if let Some(create) = &record.create {
        return Some(create.common_dir.clone().into());
    }
    let git = record
        .restore
        .as_ref()?
        .from_reclaim
        .as_ref()?
        .git
        .as_ref()?;
    git.common_dir.clone().map(Into::into)
}

/// The admin directory of a READY workspace's registration that still
/// carries the workspace's own `ckpt <nonce>` lock, if any. Reads only.
pub(crate) fn own_ready_lock(record: &crate::registry::Record) -> Option<std::path::PathBuf> {
    if record.state != crate::registry::STATE_READY {
        return None;
    }
    ready_lock(
        Path::new(&record.path),
        &recorded_common(record)?,
        &record.marker_nonce,
    )
}

/// Remove it, before a verb that writes acts on the workspace.
pub(crate) fn clear_own_ready_lock(record: &crate::registry::Record) -> Result<(), String> {
    match own_ready_lock(record) {
        Some(admin) => unlock_admin(&admin, &format!("ckpt {}", record.marker_nonce)).map(|_| ()),
        None => Ok(()),
    }
}
