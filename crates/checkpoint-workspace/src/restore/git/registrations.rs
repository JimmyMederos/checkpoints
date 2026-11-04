//! The worktree registrations of a repository, read from git's own files
//! (no git process), how they are compared with a path, ckpt's lock on one,
//! and the targeted way to drop one.
//!
//! Never `git worktree prune`: it drops EVERY registration whose tree is not
//! there right now (a worktree moved with a plain `mv`, or on a disk that is
//! not mounted), and with it that worktree's index (staged work) and HEAD.
//! `git worktree remove <path>` drops only the one named, and accepts a
//! missing tree (review round 6, finding 4).

use std::path::{Path, PathBuf};

use super::q;

/// The whitespace git trims from the end of its `gitdir` files
/// (`strbuf_rtrim`, git's own `isspace`).
const GIT_SPACE: [char; 4] = [' ', '\t', '\n', '\r'];

/// A small regular file's text: never a symlink, a FIFO or a device, never
/// an unbounded read (review round 9: a `.git` that is a FIFO hung every
/// verb).
fn read_small(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 64 * 1024 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// The `.git` path a registration's admin directory names (its `gitdir`
/// file), trimmed as git trims it and, when relative
/// (`worktree.useRelativePaths`), resolved against the admin directory,
/// never this process's working directory. The one reader of that file for
/// [`registration_of`] and [`registrations`] (review round 6, finding 7a).
pub(crate) fn gitdir_of(admin: &Path) -> Option<PathBuf> {
    let text = read_small(&admin.join("gitdir"))?;
    let back = PathBuf::from(text.trim_end_matches(GIT_SPACE));
    if back.as_os_str().is_empty() {
        return None;
    }
    Some(if back.is_relative() {
        admin.join(back)
    } else {
        back
    })
}

/// The worktree registration `dotgit` (a `.git` FILE) points at, when it is
/// one of `common`'s: `gitdir: <common>/worktrees/<name>`, a directory.
///
/// The registration must also point BACK at this `.git` (its `gitdir` file
/// names it), so a `.git` file copied from another worktree is never taken
/// for this one's: acting on it would move that worktree's HEAD and index.
/// The one other back-pointer accepted is a `.git` in a ckpt scratch
/// directory beside the tree (`.ckpt-*/<tree name>/.git`): where `ws new`
/// and `ws restore` register a worktree before its `.git` moves in, so a run
/// that stopped between the move and `git worktree repair` is recognised,
/// the scratch already gone or not (its path then compared lexically below
/// the nearest directory that resolves: review round 7, finding 1).
pub(crate) fn registration_of(dotgit: &Path, common: &Path) -> Option<PathBuf> {
    // A regular file of a `.git` file's size only: never a symlink, a FIFO
    // or a device, never an unbounded read (review round 9).
    let text = read_small(dotgit)?;
    // A relative `gitdir:` (`worktree.useRelativePaths`) is relative to the
    // `.git` file's directory, and the back-pointer to the admin directory:
    // never to this process's working directory (review round 2, 7b).
    let admin = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
    let admin = if admin.is_relative() {
        dotgit.parent()?.join(admin)
    } else {
        admin
    };
    let worktrees = std::fs::canonicalize(common.join("worktrees")).ok()?;
    let real = std::fs::canonicalize(&admin).ok()?;
    if real.parent() != Some(worktrees.as_path()) || !real.is_dir() {
        return None;
    }
    let back = gitdir_of(&real)?;
    let here = place_of(dotgit)?;
    if place_of(&back).as_ref() == Some(&here) {
        return Some(real);
    }
    let there = place_lenient(&back)?;
    // `<tree parent>/.ckpt-*/<tree name>/.git`.
    let tree = here.parent()?;
    let scratch_tree = there.parent()?;
    let scratch = scratch_tree.parent()?;
    let from_scratch = scratch.parent() == tree.parent()
        && scratch_tree.file_name() == tree.file_name()
        && scratch
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(".ckpt-"));
    from_scratch.then_some(real)
}

/// Where `p` lies when part of it is gone: resolved lexically, its nearest
/// existing ancestor resolved through the filesystem and the rest appended.
fn place_lenient(p: &Path) -> Option<PathBuf> {
    let p = checkpoint_fs::lexical_resolve(p);
    let mut rest = Vec::new();
    let mut at = p.as_path();
    loop {
        if let Ok(real) = std::fs::canonicalize(at) {
            return Some(rest.iter().rev().fold(real, |acc: PathBuf, n| acc.join(n)));
        }
        rest.push(at.file_name()?.to_os_string());
        at = at.parent()?;
    }
}

/// Where `p` lies, for comparing paths: resolved lexically, its parent
/// resolved through the filesystem (the leaf itself may be gone).
pub(crate) fn place_of(p: &Path) -> Option<PathBuf> {
    let p = checkpoint_fs::lexical_resolve(p);
    let parent = std::fs::canonicalize(p.parent()?).ok()?;
    Some(parent.join(p.file_name()?))
}

/// The forms of `p` that identify the place it names, for comparing paths:
/// normalised lexically, with its parent resolved through the filesystem
/// ([`place_of`]), and resolved whole; a form that cannot be resolved is
/// left out, never stands in as "nothing". Under `ignorecase` (a
/// case-insensitive filesystem, macOS's default) each is folded, leaf
/// included (review round 6, finding 7c).
pub(crate) fn place_keys(p: &Path, ignorecase: bool) -> Vec<std::ffi::OsString> {
    let mut forms = vec![checkpoint_fs::lexical_resolve(p)];
    forms.extend(place_of(p));
    forms.extend(std::fs::canonicalize(p).ok());
    forms
        .into_iter()
        .map(|f| {
            if ignorecase {
                f.to_string_lossy().to_lowercase().into()
            } else {
                f.into_os_string()
            }
        })
        .collect()
}

/// Whether `a` and `b` name the same place: some form of one
/// ([`place_keys`]) is a form of the other. Two paths that are both missing
/// are not "the same" because neither resolves (review round 6, finding 5).
pub(crate) fn same_place(a: &Path, b: &Path, ignorecase: bool) -> bool {
    let theirs = place_keys(b, ignorecase);
    place_keys(a, ignorecase).iter().any(|k| theirs.contains(k))
}

/// One worktree registration of a repository, read from its admin
/// directory `<common>/worktrees/<entry>/`.
#[derive(Debug, Clone)]
pub(crate) struct Registration {
    /// The admin directory.
    pub admin: PathBuf,
    /// The tree its `gitdir` names (that file's directory).
    pub tree: PathBuf,
    /// `git worktree lock` was run on it: git keeps it whatever is there.
    pub locked: bool,
    /// The lock's reason, as its `locked` file says.
    pub lock: Option<String>,
}

/// Every worktree registration of `common`, read from the files (no git
/// process), each `gitdir` read by [`gitdir_of`]. Best effort: what cannot
/// be read is left out.
pub(crate) fn registrations(common: &Path) -> Vec<Registration> {
    let Ok(entries) = std::fs::read_dir(common.join("worktrees")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let admin = entry.path();
            let back = gitdir_of(&admin)?;
            let tree = checkpoint_fs::lexical_resolve(&back)
                .parent()?
                .to_path_buf();
            Some(Registration {
                locked: std::fs::symlink_metadata(admin.join("locked")).is_ok(),
                lock: lock_reason_of(&admin),
                admin,
                tree,
            })
        })
        .collect()
}

/// The registration of `common` whose tree is at `path` ([`same_place`],
/// case-insensitive when the repository says its filesystem is).
pub(crate) fn registered_at(common: &Path, path: &Path) -> Option<Registration> {
    let all = registrations(common);
    if all.is_empty() {
        return None;
    }
    let ignorecase = crate::git::ignorecase(common);
    all.into_iter()
        .find(|r| same_place(&r.tree, path, ignorecase))
}

/// The reason `admin` is locked with, when it is.
pub(crate) fn lock_reason_of(admin: &Path) -> Option<String> {
    read_small(&admin.join("locked")).map(|text| text.trim_end_matches(GIT_SPACE).to_string())
}

/// Whether `admin` is locked with exactly `reason`, read from its `locked`
/// file, so on any git version (review round 6, finding 7b).
pub(crate) fn locked_with(admin: &Path, reason: &str) -> bool {
    lock_reason_of(admin).as_deref() == Some(reason)
}

/// Whether a lock reason is one a `ckpt ws new` or `ws restore` run writes
/// (`ckpt <nonce>`).
pub(crate) fn is_ckpt_lock(reason: &str) -> bool {
    reason.starts_with("ckpt ")
}

/// The registrations of `common` locked with `reason` (ckpt's `ckpt
/// <nonce>`: only the run holding the nonce writes it), wherever their tree
/// is or was.
pub(crate) fn locked_by(common: &Path, reason: &str) -> Vec<Registration> {
    registrations(common)
        .into_iter()
        .filter(|r| locked_with(&r.admin, reason))
        .collect()
}

/// Remove ckpt's lock from the admin directory `admin`, only when it is
/// still exactly `reason`: the `locked` file itself, as the quarantine's
/// unlock does, never `git worktree unlock` by path (with two registrations
/// naming one path git may unlock the other: review round 6, finding 6).
/// `Ok(false)`: it carries no such lock.
pub(crate) fn unlock_admin(admin: &Path, reason: &str) -> Result<bool, String> {
    if !locked_with(admin, reason) {
        return Ok(false);
    }
    let lock = admin.join("locked");
    match std::fs::remove_file(&lock) {
        Ok(()) => {}
        // Removed meanwhile (another ckpt clearing the same leftover lock).
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.to_string()),
    }
    if std::fs::symlink_metadata(&lock).is_ok() {
        return Err("it is still there".to_string());
    }
    Ok(true)
}

/// The command that removes ckpt's lock from `admin` by hand.
pub(crate) fn unlock_command(admin: &Path) -> String {
    format!("rm -- {}", q(&admin.join("locked").to_string_lossy()))
}

/// Whether the registration `admin` names a `.git` other than `dotgit`'s
/// place (a `gitdir` still naming the scratch it was made in, say): git
/// lists such a one as prunable, and a prune would lose its index and HEAD.
pub(crate) fn dangling(admin: &Path, dotgit: &Path) -> bool {
    gitdir_of(admin).and_then(|back| place_of(&back)) != place_of(dotgit)
}

/// The command that drops the registration of `tree`, only while nothing
/// is at that path, and nothing else: `git worktree remove` (it accepts a
/// missing tree), guarded so that it never runs on a tree that is there (a
/// disk mounted again: `remove` deletes a clean tree, ignored files and
/// all). `unlock`: ckpt's own lock comes off first.
pub(crate) fn remove_command(common: &Path, tree: &Path, unlock: Option<&Path>) -> String {
    let c = q(&common.to_string_lossy());
    let t = q(&tree.to_string_lossy());
    match unlock {
        Some(admin) => format!(
            "[ ! -e {t} ] && {} && git -C {c} worktree remove {t}",
            unlock_command(admin)
        ),
        None => format!("[ ! -e {t} ] && git -C {c} worktree remove {t}"),
    }
}

/// What to say of a registration that stands where a tree is to go: what
/// it is, in words. It is not ckpt's to drop, so no command is printed
/// (review round 8): a lock that is not ckpt's usually means the tree is on
/// removable media or a disk not mounted (round 7, finding 4), and one that
/// is not locked may be a worktree moved away by hand.
pub(crate) fn stale_registration(common: &Path, reg: &Registration) -> String {
    let present = std::fs::symlink_metadata(&reg.tree).is_ok();
    let lock = reg.lock.as_deref().filter(|_| reg.locked);
    let advice = if present {
        "Something is at that path: it may be that worktree; look at it first".to_string()
    } else {
        match lock {
            Some(reason) if is_ckpt_lock(reason) => format!(
                "Its tree is not there, and it carries a lock of ckpt's (`{reason}`): an \
                 unfinished `ckpt ws new` or `ckpt ws restore` made it (`ckpt ws list` shows \
                 it; `--abandon` it, or let it finish)"
            ),
            Some(reason) => format!(
                "Its tree is not there, and it is LOCKED (`{reason}`): a lock usually means its \
                 tree is on removable media or a disk not mounted right now, and git keeps it \
                 for that"
            ),
            None => "Its tree is not there (moved away by hand, on a disk not mounted, or \
                     deleted)"
                .to_string(),
        }
    };
    format!(
        "{} has a worktree registered at {} ({}{}); a tree attached there would be taken for \
         that worktree (its branch, its index). {advice}. ckpt leaves it alone: whether to drop \
         it is yours to decide (not with `git worktree prune`, which drops every registration \
         whose tree is not there right now)",
        common.display(),
        reg.tree.display(),
        reg.admin.display(),
        if reg.locked { ", LOCKED" } else { "" },
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let base =
            std::env::temp_dir().join(format!("ckpt-same-place-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("dir")).unwrap();
        std::fs::canonicalize(base).unwrap()
    }

    #[test]
    fn two_missing_paths_are_not_the_same_place() {
        let base = scratch("missing");
        let a = base.join("gone/one");
        let b = base.join("also-gone/two");
        assert!(!same_place(&a, &b, false));
        assert!(!same_place(&a, &b, true));
        // The same missing path, written two ways, is.
        assert!(same_place(&a, &base.join("gone/./x/../one"), false));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn case_counts_only_under_ignorecase() {
        let base = scratch("case");
        let a = base.join("dir/Slot-01");
        let b = base.join("DIR/slot-01");
        assert!(!same_place(&a, &b, false));
        assert!(same_place(&a, &b, true));
        // The leaf alone differing in case.
        assert!(same_place(
            &base.join("dir/AGENT"),
            &base.join("dir/agent"),
            true
        ));
        assert!(!same_place(
            &base.join("dir/AGENT"),
            &base.join("dir/agent"),
            false
        ));
        assert!(!same_place(
            &base.join("dir/agent"),
            &base.join("dir/agent2"),
            true
        ));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn a_gitdir_is_read_as_git_reads_it() {
        let base = scratch("gitdir");
        let admin = base.join("dir");
        std::fs::write(admin.join("gitdir"), "/some/tree/.git \r\n").unwrap();
        assert_eq!(gitdir_of(&admin), Some(PathBuf::from("/some/tree/.git")));
        std::fs::write(admin.join("gitdir"), "../../tree/.git\n").unwrap();
        assert_eq!(gitdir_of(&admin), Some(admin.join("../../tree/.git")));
        std::fs::write(admin.join("gitdir"), "\n").unwrap();
        assert_eq!(gitdir_of(&admin), None);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn only_the_exact_reason_is_ckpts_lock() {
        let base = scratch("lock");
        let admin = base.join("dir");
        assert!(!locked_with(&admin, "ckpt abc"));
        std::fs::write(admin.join("locked"), "ckpt abc\n").unwrap();
        assert!(locked_with(&admin, "ckpt abc"));
        assert!(!locked_with(&admin, "ckpt abcd"));
        std::fs::write(admin.join("locked"), "added with --lock\n").unwrap();
        assert!(!locked_with(&admin, "ckpt abc"));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn unlock_admin_removes_only_its_own_lock() {
        let base = scratch("unlock");
        let admin = base.join("dir");
        assert_eq!(unlock_admin(&admin, "ckpt abc"), Ok(false));
        std::fs::write(admin.join("locked"), "on the usb disk\n").unwrap();
        assert_eq!(unlock_admin(&admin, "ckpt abc"), Ok(false));
        assert!(admin.join("locked").exists(), "the owner's lock is kept");
        std::fs::write(admin.join("locked"), "ckpt abc\n").unwrap();
        assert_eq!(unlock_admin(&admin, "ckpt abc"), Ok(true));
        assert!(!admin.join("locked").exists());
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn a_stale_registrations_lock_is_the_owners_to_judge() {
        let base = scratch("stale");
        let common = base.join("repo/.git");
        let reg = |lock: Option<&str>| Registration {
            admin: common.join("worktrees/wt"),
            tree: base.join("gone/wt"),
            locked: lock.is_some(),
            lock: lock.map(str::to_string),
        };
        for lock in [Some("on the usb disk"), Some("ckpt 0123"), None] {
            let said = stale_registration(&common, &reg(lock));
            assert!(said.contains("yours to decide"), "{said}");
            assert!(
                !said.contains("worktree unlock")
                    && !said.contains("worktree remove")
                    && !said.contains("rm "),
                "no git surgery on a registration that is not ckpt's: {said}"
            );
            if let Some(reason) = lock {
                assert!(said.contains(&format!("`{reason}`")), "{said}");
            }
        }
        let ours = stale_registration(&common, &reg(Some("ckpt 0123")));
        assert!(ours.contains("--abandon"), "{ours}");
        let _ = std::fs::remove_dir_all(base);
    }
}
