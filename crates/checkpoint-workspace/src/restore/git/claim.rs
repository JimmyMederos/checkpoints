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
use super::{q, run, run_writing};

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

/// The commands that drop a registration left in ckpt's own scratch
/// (`.ckpt-*/<tree>`, which holds nothing but that registration's `.git`),
/// and nothing else; `None` for any other path.
pub(crate) fn scratch_drop(common: &Path, tree: &Path) -> Option<Vec<String>> {
    let scratch = tree.parent()?;
    if !scratch
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(".ckpt-"))
    {
        return None;
    }
    let mut out = Vec::new();
    if std::fs::symlink_metadata(tree).is_ok() {
        out.push(format!(
            "rm -f -- {} && rmdir -- {} {}",
            q(&tree.join(".git").to_string_lossy()),
            q(&tree.to_string_lossy()),
            q(&scratch.to_string_lossy())
        ));
    }
    out.push(remove_command(common, tree, None));
    Some(out)
}

/// Let go of what the run made in git: its registration at the target,
/// when it still names the scratch, is pointed at the tree (and checked to
/// be the same registration after); every lock carrying the run's reason is
/// removed by admin directory; a registration left in ckpt's own scratch is
/// named with its guarded removal. Nothing else is touched. What was done,
/// and the commands ckpt did not run.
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
                     was made in{}; ckpt left it as it is",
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
        match unlock_admin(&reg.admin, c.reason) {
            Ok(_) => done.push(format!(
                "ckpt's lock on the worktree registered at {} was removed",
                reg.tree.display()
            )),
            Err(e) => commands.push(format!(
                "{}  # ckpt's lock on {} ({e})",
                unlock_command(&reg.admin),
                reg.tree.display()
            )),
        }
        if let Some(drop) = scratch_drop(c.common, &reg.tree) {
            commands.extend(drop);
        }
    }
    (done, commands)
}

/// `ckpt <nonce>` left on the registration of a READY workspace's tree (a
/// run stopped between its ready record and its unlock): removed, by admin
/// directory, by whatever next loads the record. Best effort: a lock that
/// cannot be removed stays for the next load.
pub(crate) fn clear_ready_lock(tree: &Path, nonce: &str) {
    let dotgit = tree.join(".git");
    let Ok(text) = std::fs::read_to_string(&dotgit) else {
        return;
    };
    let Some(admin) = text.trim().strip_prefix("gitdir:").map(str::trim) else {
        return;
    };
    let admin = Path::new(admin);
    let admin = if admin.is_relative() {
        tree.join(admin)
    } else {
        admin.to_path_buf()
    };
    if admin
        .parent()
        .and_then(|p| p.file_name())
        .is_some_and(|n| n == "worktrees")
    {
        let _ = unlock_admin(&admin, &format!("ckpt {nonce}"));
    }
}
