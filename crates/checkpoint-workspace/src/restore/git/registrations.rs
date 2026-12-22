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
    read_if_there(path).ok().flatten()
}

/// [`read_small`], where a file that is there and cannot be read is an error:
/// no permission, or a program that holds it. `None`: there is no such file,
/// or it is none of git's (a folder, too large, not text).
fn read_if_there(path: &Path) -> std::io::Result<Option<String>> {
    use std::io::ErrorKind::{InvalidData, NotADirectory, NotFound};
    let read = || {
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.is_file() || meta.len() > 64 * 1024 {
            return Ok(None);
        }
        checkpoint_fs::wait_limit::bounded(|| std::fs::read_to_string(path)).map(Some)
    };
    match read() {
        Err(e) if matches!(e.kind(), NotFound | NotADirectory | InvalidData) => Ok(None),
        answer => answer,
    }
}

/// The `.git` path a registration's admin directory names (its `gitdir`
/// file), trimmed as git trims it and, when relative
/// (`worktree.useRelativePaths`), resolved against the admin directory,
/// never this process's working directory. The one reader of that file for
/// [`registration_of`] and [`registrations`] (review round 6, finding 7a).
pub(crate) fn gitdir_of(admin: &Path) -> Option<PathBuf> {
    gitdir_in(admin, &read_small(&admin.join("gitdir"))?)
}

/// What `text`, the `gitdir` file of `admin`, names.
fn gitdir_in(admin: &Path, text: &str) -> Option<PathBuf> {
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
/// Only for registrations ckpt did not make: its own are found by their
/// exact lock ([`crate::register::admin::find_by_lock`]).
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
    let worktrees = checkpoint_fs::ntfs::real_path(&common.join("worktrees")).ok()?;
    let real = checkpoint_fs::ntfs::real_path(&admin).ok()?;
    if !real
        .parent()
        .is_some_and(|parent| checkpoint_fs::ntfs::same_path(parent, &worktrees))
        || !real.is_dir()
    {
        return None;
    }
    let back = gitdir_of(&real)?;
    // The registration must name this very `.git` back (registrations
    // ckpt did not make are only read; its own are found by their lock).
    let same_place = match (place_of(&back), place_of(dotgit)) {
        (Some(a), Some(b)) => checkpoint_fs::ntfs::same_path(&a, &b),
        // A place that cannot be found is no match, not even for another.
        _ => false,
    };
    same_place.then_some(real)
}

/// Where `p` lies, for comparing paths: its parent resolved through the
/// filesystem (the leaf itself may be gone), which follows a link before a `..`
/// behind it, and lexically where that is not there.
pub(crate) fn place_of(p: &Path) -> Option<PathBuf> {
    let at = |p: &Path| {
        let parent = checkpoint_fs::ntfs::real_path(p.parent()?).ok()?;
        Some(parent.join(p.file_name()?))
    };
    at(p).or_else(|| at(&checkpoint_fs::lexical_resolve(p)))
}

/// The forms of a path that identify the place it names, for comparing
/// paths: normalised lexically, with its parent resolved through the
/// filesystem ([`place_of`]), and resolved whole; a form that cannot be
/// resolved is left out, never stands in as "nothing".
pub(crate) struct Place {
    forms: Vec<PathBuf>,
    /// A case-insensitive filesystem by the repository's word (macOS's
    /// default): forms are compared folded, leaf included (review round 6,
    /// finding 7c).
    ignorecase: bool,
}

impl Place {
    pub(crate) fn of(p: &Path, ignorecase: bool) -> Place {
        let mut forms = vec![checkpoint_fs::lexical_resolve(p)];
        forms.extend(place_of(p));
        forms.extend(checkpoint_fs::ntfs::real_path(p).ok());
        Place { forms, ignorecase }
    }

    /// Some form of one is a form of the other. On Windows forms compare
    /// as NTFS compares them, `\\?\` prefix and letter case aside
    /// (`checkpoint_fs::ntfs::same_path`, docs/HAZARDS.md W31), whatever
    /// the repository says; elsewhere byte for byte, or folded under
    /// `ignorecase`.
    pub(crate) fn is(&self, other: &Place) -> bool {
        let fold = |f: &PathBuf| -> std::ffi::OsString {
            if self.ignorecase || other.ignorecase {
                f.to_string_lossy().to_lowercase().into()
            } else {
                f.clone().into_os_string()
            }
        };
        self.forms.iter().any(|mine| {
            other.forms.iter().any(|theirs| {
                if cfg!(windows) {
                    checkpoint_fs::ntfs::same_path(mine, theirs)
                } else {
                    fold(mine) == fold(theirs)
                }
            })
        })
    }
}

/// Whether `a` and `b` name the same place ([`Place::is`]). Two paths that
/// are both missing are not "the same" because neither resolves (review
/// round 6, finding 5).
pub(crate) fn same_place(a: &Path, b: &Path, ignorecase: bool) -> bool {
    Place::of(a, ignorecase).is(&Place::of(b, ignorecase))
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
/// be read is left out ([`registered_at`] does not leave it out).
pub(crate) fn registrations(common: &Path) -> Vec<Registration> {
    registrations_and_unread(common).0
}

/// [`registrations`], and why the first one left out could not be read.
fn registrations_and_unread(common: &Path) -> (Vec<Registration>, Option<String>) {
    let mut unread = None;
    let mut cannot = |path: &Path, e: std::io::Error| {
        unread.get_or_insert_with(|| format!("{} cannot be read ({e})", path.display()));
    };
    let worktrees = common.join("worktrees");
    let entries = match std::fs::read_dir(&worktrees) {
        Ok(entries) => Some(entries),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            cannot(&worktrees, e);
            None
        }
    };
    let mut found = Vec::new();
    for entry in entries.into_iter().flatten() {
        let admin = match entry {
            Ok(entry) => entry.path(),
            Err(e) => {
                cannot(&worktrees, e);
                continue;
            }
        };
        let gitdir = admin.join("gitdir");
        let back = match read_if_there(&gitdir) {
            Ok(text) => text.and_then(|text| gitdir_in(&admin, &text)),
            Err(e) => {
                cannot(&gitdir, e);
                continue;
            }
        };
        let Some(tree) = back.and_then(|back| {
            let back = checkpoint_fs::lexical_resolve(&back);
            back.parent().map(Path::to_path_buf)
        }) else {
            continue;
        };
        found.push(Registration {
            // One that cannot be looked at is not unlocked.
            locked: !crate::staging::gone(&admin.join("locked")),
            lock: lock_reason_of(&admin),
            admin,
            tree,
        });
    }
    (found, unread)
}

/// The registration of `common` whose tree is at `path` ([`same_place`],
/// case-insensitive when the repository says its filesystem is). `Err`: none
/// was found, but one could not be read, and that may be it.
pub(crate) fn registered_at(common: &Path, path: &Path) -> Result<Option<Registration>, String> {
    let (all, unread) = registrations_and_unread(common);
    if !all.is_empty() {
        let ignorecase = crate::git::ignorecase(common);
        let mut all = all.into_iter();
        if let Some(reg) = all.find(|r| same_place(&r.tree, path, ignorecase)) {
            return Ok(Some(reg));
        }
    }
    match unread {
        None => Ok(None),
        Some(why) => Err(format!(
            "whether git has a worktree registered at {} cannot be told: {why}",
            path.display()
        )),
    }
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
/// `Ok(false)`: it carries no such lock. One that cannot be read can be it.
pub(crate) fn unlock_admin(admin: &Path, reason: &str) -> Result<bool, String> {
    let lock = admin.join("locked");
    match read_if_there(&lock) {
        Ok(_) if locked_with(admin, reason) => {}
        Ok(_) => return Ok(false),
        Err(e) => return Err(format!("{} cannot be read ({e})", lock.display())),
    }
    match checkpoint_fs::wait_limit::bounded(|| std::fs::remove_file(&lock)) {
        Ok(()) => {}
        // Removed meanwhile (another ckpt clearing the same leftover lock).
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.to_string()),
    }
    match crate::staging::there(&lock) {
        Ok(false) => Ok(true),
        Ok(true) => Err("it is still there".to_string()),
        Err(e) => Err(format!("whether it is gone cannot be told ({e})")),
    }
}

/// The command that removes ckpt's lock from `admin` by hand.
pub(crate) fn unlock_command(admin: &Path) -> String {
    crate::reclaim::advice::remove_file(&admin.join("locked").to_string_lossy())
}

/// The command that drops the registration of `tree`, only while nothing
/// is at that path, and nothing else: `git worktree remove` (it accepts a
/// missing tree), guarded so that it never runs on a tree that is there (a
/// disk mounted again: `remove` deletes a clean tree, ignored files and
/// all). `unlock`: ckpt's own lock comes off first.
pub(crate) fn remove_command(common: &Path, tree: &Path, unlock: Option<&Path>) -> String {
    let c = q(&common.to_string_lossy());
    let t = q(&tree.to_string_lossy());
    if cfg!(windows) {
        // For PowerShell, which has no `&&`; nobody asks for `unlock` there.
        return format!(
            "if (-not (Test-Path -LiteralPath {t})) {{ git -C {c} worktree remove {t} }}"
        );
    }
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
    let there = crate::staging::there(&reg.tree);
    let lock = reg.lock.as_deref().filter(|_| reg.locked);
    let advice = if let Err(err) = &there {
        format!("Whether its tree is there cannot be told ({err})")
    } else if matches!(there, Ok(true)) {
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
            None if reg.locked => "Its tree is not there, and it is LOCKED, for a reason that \
                                   could not be read: a lock usually means its tree is on \
                                   removable media or a disk not mounted right now, and git \
                                   keeps it for that"
                .to_string(),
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

    fn scratch(label: &str) -> checkpoint_testdir::TestDir {
        let base =
            std::env::temp_dir().join(format!("ckpt-same-place-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("dir")).unwrap();
        checkpoint_testdir::TestDir::adopt(std::fs::canonicalize(base).unwrap())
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
        let _ = std::fs::remove_dir_all(&base);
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
        let _ = std::fs::remove_dir_all(&base);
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
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A registration that cannot be read may be the one at the path; one that
    /// is no registration, or that is found, is no reason to stop.
    #[test]
    fn a_registration_that_cannot_be_read_is_not_taken_for_none() {
        use std::os::unix::fs::PermissionsExt as _;
        let base = scratch("unread");
        let common = base.join("repo.git");
        let path = base.join("gone/tree");
        assert!(matches!(registered_at(&common, &path), Ok(None)));
        for entry in ["other", "half-made", "odd", "here"] {
            std::fs::create_dir_all(common.join("worktrees").join(entry)).unwrap();
        }
        let gitdir = |entry: &str| common.join("worktrees").join(entry).join("gitdir");
        std::fs::write(common.join("worktrees/a-file"), "x").unwrap();
        std::fs::write(gitdir("odd"), b"/\xff/.git\n").unwrap();
        std::fs::write(gitdir("other"), "/elsewhere/.git\n").unwrap();
        assert!(matches!(registered_at(&common, &path), Ok(None)));

        let mode = |bits| std::fs::Permissions::from_mode(bits);
        std::fs::set_permissions(gitdir("other"), mode(0o000)).unwrap();
        if std::fs::read(gitdir("other")).is_err() {
            // Not as root, who may read it all the same.
            let why = registered_at(&common, &path).unwrap_err();
            assert!(why.contains("other/gitdir cannot be read"), "{why}");
            assert!(registrations(&common).is_empty());
        }
        let here = format!("{}\n", path.join(".git").display());
        std::fs::write(gitdir("here"), here).unwrap();
        let found = registered_at(&common, &path).unwrap().unwrap();
        assert_eq!(found.admin, common.join("worktrees/here"));
        std::fs::set_permissions(gitdir("other"), mode(0o600)).unwrap();
        let _ = std::fs::remove_dir_all(&base);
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
        let _ = std::fs::remove_dir_all(&base);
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
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A lock that cannot be read is a lock, and can be anybody's.
    #[test]
    fn a_lock_that_cannot_be_read_is_not_taken_for_none() {
        use std::os::unix::fs::PermissionsExt as _;
        let base = scratch("unread-lock");
        let common = base.join("repo.git");
        let admin = common.join("worktrees/here");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("gitdir"), "/elsewhere/.git\n").unwrap();
        let lock = admin.join("locked");
        std::fs::write(&lock, "ckpt abc\n").unwrap();
        let mode = |bits| std::fs::Permissions::from_mode(bits);
        std::fs::set_permissions(&lock, mode(0o000)).unwrap();
        if std::fs::read(&lock).is_err() {
            // Not as root, who may read it all the same.
            let found = registrations(&common);
            assert!(found[0].locked && found[0].lock.is_none(), "{found:?}");
            let why = unlock_admin(&admin, "ckpt abc").unwrap_err();
            assert!(why.contains("locked cannot be read"), "{why}");
            assert!(lock.exists());
        }
        std::fs::set_permissions(&lock, mode(0o600)).unwrap();
        // The tree it names cannot be looked at: not "its tree is not there".
        let hidden = base.join("hidden");
        std::fs::create_dir(&hidden).unwrap();
        let reg = Registration {
            admin,
            tree: hidden.join("tree"),
            locked: false,
            lock: None,
        };
        std::fs::set_permissions(&hidden, mode(0o000)).unwrap();
        let said = stale_registration(&common, &reg);
        let root = std::fs::read_dir(&hidden).is_ok();
        std::fs::set_permissions(&hidden, mode(0o700)).unwrap();
        assert!(root || said.contains("cannot be told"), "{said}");
        let _ = std::fs::remove_dir_all(&base);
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
        let unread = Registration {
            locked: true,
            ..reg(None)
        };
        let said = stale_registration(&common, &unread);
        assert!(said.contains("a reason that could not be read"), "{said}");
        let ours = stale_registration(&common, &reg(Some("ckpt 0123")));
        assert!(ours.contains("--abandon"), "{ours}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
