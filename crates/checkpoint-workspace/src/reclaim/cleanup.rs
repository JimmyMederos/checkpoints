//! Removing the version-control bookkeeping a deleted tree leaves behind.
//!
//! A linked git worktree is registered in its shared repository as
//! `<common>/worktrees/<id>/`, with a `gitdir` file naming the worktree's
//! `.git` file. Deleting the tree leaves that entry dangling (`git worktree
//! list` shows it `prunable`, and the branch stays "checked out" there until
//! it is pruned). `git worktree prune` is the sanctioned cleanup, but it is
//! repository-wide: it would also drop the registrations of every other
//! worktree whose directory is merely unavailable right now (an unmounted
//! disk), and reclaim has no business with those. So the removal is
//! targeted at exactly the entry this reclaim recorded, and only when it is
//! provably that entry:
//!
//! - its directory sits directly under `<common>/worktrees/`;
//! - its `gitdir` file names the `.git` path the tree had;
//! - it is not locked (a lock a stale reclaim's quarantine took itself, see
//!   [`quarantine_lock`], does not count: it is this reclaim's);
//! - there is no staged or busy index in the registration.
//!
//! Anything else is reported (`skipped`, with why and the command to run)
//! and never forced. The entry is removed through the same handle-relative
//! machinery as the tree.

use std::path::{Path, PathBuf};

use checkpoint_fs::PlatformRootedDir;

use super::delete::remove_contents;
use crate::registry::{Record, VcsCleanup, STATE_READY};

fn finished(cleanup: &VcsCleanup, state: &str, detail: impl Into<String>) -> VcsCleanup {
    VcsCleanup {
        state: state.to_string(),
        detail: Some(detail.into()),
        ..cleanup.clone()
    }
}

/// `<parent resolved>/<name>/.git` for a `.git` path whose tree no longer
/// exists, so it compares with a path that was resolved while it did.
/// The reason a stale reclaim writes into a quarantined linked worktree's
/// `locked` file (docs/HAZARDS.md H114): git then neither lists the moved
/// worktree as prunable nor lets `git worktree prune` remove its
/// registration while it waits.
pub(crate) const QUARANTINE_LOCK: &str = "ckpt-quarantine";

fn lock_reason(workspace_id: &str, op: &str) -> String {
    format!("{QUARANTINE_LOCK} {workspace_id} {op}: moved into the trash area until its purge\n")
}

/// Is the registration at `admin` locked by a stale reclaim's quarantine
/// (any workspace, any operation)? A lock of anyone else's is not.
pub(crate) fn is_quarantine_lock(admin: &Path) -> bool {
    checkpoint_fs::wait_limit::bounded(|| std::fs::read_to_string(admin.join("locked")))
        .is_ok_and(|text| text.starts_with(&format!("{QUARANTINE_LOCK} ")))
}

/// Is the registration at `admin` still locked by this operation? A lock that
/// is there and cannot be read is taken for it: nobody else could have locked
/// the registration while that one was on it.
pub(crate) fn is_lock_of(admin: &Path, workspace_id: &str, op: &str) -> bool {
    match checkpoint_fs::wait_limit::bounded(|| std::fs::read_to_string(admin.join("locked"))) {
        Ok(text) => text == lock_reason(workspace_id, op),
        Err(err) => err.kind() != std::io::ErrorKind::NotFound,
    }
}

/// The recorded registration, shown to be this tree's: directly under
/// `<common>/worktrees/`, a directory, its `gitdir` naming the tree's `.git`.
fn proven_entry(cleanup: &VcsCleanup) -> Result<PathBuf, String> {
    if cleanup.kind != "git-worktree" {
        return Err("an unknown kind of version-control bookkeeping".to_string());
    }
    let admin = PathBuf::from(&cleanup.admin_dir);
    let worktrees = Path::new(&cleanup.common_dir).join("worktrees");
    if !admin
        .parent()
        .is_some_and(|parent| checkpoint_fs::ntfs::same_path(parent, &worktrees))
    {
        return Err(format!(
            "{} is not directly under {}",
            admin.display(),
            worktrees.display()
        ));
    }
    match std::fs::symlink_metadata(&admin) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err("the registration is not a directory".to_string()),
        Err(err) => return Err(format!("the registration cannot be inspected: {err}")),
    }
    let said = checkpoint_fs::wait_limit::bounded(|| std::fs::read_to_string(admin.join("gitdir")))
        .map_err(|err| format!("its gitdir file cannot be read: {err}"))?;
    if !checkpoint_fs::ntfs::same_path(
        &normalized(said.trim()),
        &normalized(&cleanup.gitdir_expect),
    ) {
        return Err(format!(
            "its gitdir names {}, not {}",
            said.trim(),
            cleanup.gitdir_expect
        ));
    }
    Ok(admin)
}

/// Lock the recorded registration for a quarantine. Writes the `locked`
/// file only when there is none (`create_new`): a lock of the user's makes
/// this an error (the plan refuses a locked worktree before it gets here),
/// and an existing quarantine lock of this operation is kept (a resumed run).
/// When the workspace was ready before this operation, as `record` has it, no
/// other quarantine of it is under way, and a lock of one was left by a move
/// back that was killed before it could take it off. That one, and no other,
/// is replaced.
pub(crate) fn quarantine_lock(
    cleanup: &VcsCleanup,
    record: &Record,
    op: &str,
) -> Result<(), String> {
    lock_for(
        cleanup,
        &record.workspace_id,
        op,
        record.state == STATE_READY,
    )
}

fn lock_for(
    cleanup: &VcsCleanup,
    workspace_id: &str,
    op: &str,
    was_ready: bool,
) -> Result<(), String> {
    let admin = proven_entry(cleanup)?;
    let reason = lock_reason(workspace_id, op);
    let lock = admin.join("locked");
    let left = format!("{QUARANTINE_LOCK} {workspace_id} ");
    if was_ready
        && checkpoint_fs::wait_limit::bounded(|| std::fs::read_to_string(&lock))
            .is_ok_and(|text| text.starts_with(&left) && text != reason)
    {
        checkpoint_fs::wait_limit::bounded(|| std::fs::remove_file(&lock))
            .map_err(|err| format!("an older lock of ckpt's could not be removed: {err}"))?;
    }
    // It may be there, with a lease on it: `create_new` waits for that too.
    match checkpoint_fs::wait_limit::bounded(|| {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock)
    }) {
        Ok(mut file) => {
            use std::io::Write as _;
            checkpoint_fs::barriers::file();
            file.write_all(reason.as_bytes())
                .and_then(|()| file.sync_all())
                .map_err(|err| format!("the lock could not be written: {err}"))
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            match checkpoint_fs::wait_limit::bounded(|| std::fs::read_to_string(&lock)) {
                Ok(text) if text == reason => Ok(()),
                _ => {
                    Err("the worktree is locked by someone else (`git worktree lock`)".to_string())
                }
            }
        }
        Err(err) => Err(format!("the lock could not be written: {err}")),
    }
}

/// Remove this operation's quarantine lock, and only it. Best effort: a
/// registration that is gone or locked by someone else is left as it is.
/// Returns whether this operation's lock may still be there.
pub(crate) fn quarantine_unlock(cleanup: &VcsCleanup, workspace_id: &str, op: &str) -> bool {
    let admin = Path::new(&cleanup.admin_dir);
    if proven_entry(cleanup).is_err() {
        return is_lock_of(admin, workspace_id, op);
    }
    let lock = admin.join("locked");
    match checkpoint_fs::wait_limit::bounded(|| std::fs::read_to_string(&lock)) {
        Ok(text) if text == lock_reason(workspace_id, op) => {
            checkpoint_fs::wait_limit::bounded(|| std::fs::remove_file(&lock)).is_err()
        }
        Ok(_) => false,
        Err(err) => err.kind() != std::io::ErrorKind::NotFound,
    }
}

fn normalized(dotgit: &str) -> PathBuf {
    let path = Path::new(dotgit);
    let resolved = (|| {
        let tree = path.parent()?;
        let parent = checkpoint_fs::ntfs::real_path(tree.parent()?).ok()?;
        Some(parent.join(tree.file_name()?).join(path.file_name()?))
    })();
    resolved.unwrap_or_else(|| path.to_path_buf())
}

/// Remove the recorded worktree registration. Idempotent: an entry that is
/// already gone is `done`. Never an error: the outcome is data.
pub fn run(cleanup: &VcsCleanup) -> VcsCleanup {
    run_checked(cleanup).unwrap_or_else(|err| finished(cleanup, "skipped", err.message))
}

/// Reclaim must stay resumable when the registration itself holds a draft.
/// A skipped cleanup alone would let a stale sweep report a successful purge.
pub(super) fn run_checked(cleanup: &VcsCleanup) -> Result<VcsCleanup, super::Blocker> {
    if cleanup.state != "pending" {
        return Ok(cleanup.clone());
    }
    if cleanup.kind != "git-worktree" {
        return Ok(finished(cleanup, "skipped", "an unknown kind of cleanup"));
    }
    let admin = Path::new(&cleanup.admin_dir);
    let worktrees = Path::new(&cleanup.common_dir).join("worktrees");
    let Some(name) = admin.file_name().and_then(|n| n.to_str()) else {
        return Ok(finished(
            cleanup,
            "skipped",
            "the recorded entry has no name",
        ));
    };
    if !admin
        .parent()
        .is_some_and(|parent| checkpoint_fs::ntfs::same_path(parent, &worktrees))
    {
        return Ok(finished(
            cleanup,
            "skipped",
            format!(
                "{} is not directly under {}",
                admin.display(),
                worktrees.display()
            ),
        ));
    }
    match std::fs::symlink_metadata(admin) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(finished(cleanup, "skipped", "the entry is not a directory")),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(finished(
                cleanup,
                "done",
                "the registration was already gone",
            ));
        }
        Err(err) => {
            return Ok(finished(
                cleanup,
                "skipped",
                format!("cannot inspect the entry: {err}"),
            ));
        }
    }
    // Only this registration is ever named for removal: never `git worktree
    // prune`, which drops every registration whose tree is not there right
    // now (a worktree moved away, or on a disk not mounted) with its index
    // and HEAD (review round 6, finding 4). The tree is gone, so `git
    // worktree remove` of its path drops only the registration.
    let tree = Path::new(&cleanup.gitdir_expect)
        .parent()
        .unwrap_or(Path::new(&cleanup.gitdir_expect));
    let common = Path::new(&cleanup.common_dir);
    let drop_hint = || {
        format!(
            "{} drops it and no other",
            super::advice::code(&crate::restore::git::remove_command(common, tree, None))
        )
    };
    let gitdir = admin.join("gitdir");
    let said = match checkpoint_fs::wait_limit::bounded(|| std::fs::read_to_string(&gitdir)) {
        Ok(text) => text.trim().to_string(),
        Err(err) => {
            return Ok(finished(
                cleanup,
                "skipped",
                format!(
                    "cannot read its gitdir file ({err}), so neither ckpt nor git can tell which \
                     tree it is; it is left alone, for you to look at"
                ),
            ));
        }
    };
    if !checkpoint_fs::ntfs::same_path(&normalized(&said), &normalized(&cleanup.gitdir_expect)) {
        return Ok(finished(
            cleanup,
            "skipped",
            format!(
                "its gitdir names {said}, not {}: it is another worktree's now, and is left alone",
                cleanup.gitdir_expect
            ),
        ));
    }
    if !crate::staging::gone(&admin.join("locked")) && !is_quarantine_lock(admin) {
        // Another lock is never removed here, and none is offered for
        // removal: a lock usually means the tree is on removable media or a
        // disk not mounted (review round 7, finding 4).
        let Some(reason) = crate::restore::git::lock_reason_of(admin) else {
            return Ok(finished(
                cleanup,
                "skipped",
                "the registration is locked, and its `locked` file could not be read; it is \
                 left alone"
                    .to_string(),
            ));
        };
        let whose = if crate::restore::git::is_ckpt_lock(&reason) {
            if cfg!(windows) {
                "by an unfinished `ckpt ws new` or `ckpt ws restore` (`ckpt ws list` shows it, \
                 with how to end it)"
            } else {
                "by an unfinished `ckpt ws new` or `ckpt ws restore` (`ckpt ws list` shows it; \
                 finish or `--abandon` it first)"
            }
            .to_string()
        } else {
            "by someone else: a lock usually means its tree is on removable media or a disk \
             not mounted, and git keeps it for that; whether to drop it is yours to decide"
                .to_string()
        };
        return Ok(finished(
            cleanup,
            "skipped",
            format!("the registration is locked (`{reason}`) {whose}; it is left alone"),
        ));
    }
    // A crash may have left only this registration. Its index could
    // have changed since the last look through the worktree's .git file.
    if !crate::staging::gone(&admin.join("index"))
        || !crate::staging::gone(&admin.join("index.lock"))
    {
        let stopped = |code, why: &str| {
            super::Blocker::from_code(
                code,
                format!(
                    "The tree is already gone. Its registration at {} was kept because {why}. \
                     Preserve the index before Git prunes it",
                    admin.display()
                ),
            )
        };
        match super::vcs::staged(admin) {
            Ok(false) => {}
            Ok(true) => return Err(stopped("ws/reclaim-staged", "it holds staged changes")),
            Err(why) => {
                return Err(stopped(
                    "ws/vcs-unknown",
                    &format!("the index could not be checked ({why})"),
                ))
            }
        }
    }
    let removal = (|| -> Result<(), checkpoint_format::CheckpointError> {
        let parent = PlatformRootedDir::open(&worktrees)?;
        let entry = parent.open_child_root(name)?;
        remove_contents(&entry, &mut |_| {})?;
        drop(entry);
        crate::staging::remove_emptied(&parent, name)
    })();
    Ok(match removal {
        Ok(()) => finished(cleanup, "done", "removed the worktree registration"),
        Err(err) => finished(
            cleanup,
            "skipped",
            format!(
                "removing the registration failed ({}); {}",
                err.message,
                drop_hint()
            ),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(admin: &Path, common: &Path, expect: &str) -> VcsCleanup {
        VcsCleanup {
            kind: "git-worktree".into(),
            admin_dir: admin.to_string_lossy().into_owned(),
            common_dir: common.to_string_lossy().into_owned(),
            gitdir_expect: expect.into(),
            state: "pending".into(),
            detail: None,
        }
    }

    fn setup(label: &str) -> (checkpoint_testdir::TestDir, PathBuf, PathBuf) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "ckpt-ws-cleanup-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let base = {
            std::fs::create_dir_all(&base).unwrap();
            std::fs::canonicalize(base).unwrap()
        };
        let base = checkpoint_testdir::TestDir::adopt(base);
        let common = base.join("repo/.git");
        let admin = common.join("worktrees/w1");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("HEAD"), "ref: refs/heads/x\n").unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        std::fs::create_dir_all(base.join("ws")).unwrap();
        let dotgit = base.join("ws/w1/.git");
        std::fs::write(admin.join("gitdir"), format!("{}\n", dotgit.display())).unwrap();
        (base, common, admin)
    }

    #[test]
    fn it_removes_exactly_the_recorded_registration() {
        let (base, common, admin) = setup("ok");
        let other = common.join("worktrees/other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("gitdir"), "/gone/other/.git\n").unwrap();
        let expect = base.join("ws/w1/.git").to_string_lossy().into_owned();
        let done = run(&pending(&admin, &common, &expect));
        assert_eq!(done.state, "done", "{done:?}");
        assert!(!admin.exists());
        assert!(other.exists(), "a neighbour's registration is not touched");
        // Idempotent: running it again is still done.
        let again = run(&pending(&admin, &common, &expect));
        assert_eq!(again.state, "done");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A move back that was killed before it took its lock off leaves a ready
    /// workspace that Git calls locked. The next quarantine of that workspace
    /// takes the lock over; nobody else's is touched.
    #[test]
    fn only_a_lock_that_ckpt_left_on_this_ready_workspace_is_taken_over() {
        let (base, common, admin) = setup("left-lock");
        let expect = base.join("ws/w1/.git").to_string_lossy().into_owned();
        let cleanup = pending(&admin, &common, &expect);
        let lock = admin.join("locked");
        let left = lock_reason("ws-01", "op-old");
        let others = [
            lock_reason("ws-02", "op-old"),
            lock_reason("ws-011", "op-old"),
            "ckpt 0123\n".to_string(),
            String::new(),
        ];
        for (text, ready) in others
            .iter()
            .map(|text| (text, true))
            .chain([(&left, false)])
        {
            std::fs::write(&lock, text).unwrap();
            let refused = lock_for(&cleanup, "ws-01", "op-new", ready);
            assert!(refused.is_err(), "{text:?}");
            assert_eq!(&std::fs::read_to_string(&lock).unwrap(), text);
        }
        for _ in 0..2 {
            lock_for(&cleanup, "ws-01", "op-new", true).unwrap();
            let now = std::fs::read_to_string(&lock).unwrap();
            assert_eq!(now, lock_reason("ws-01", "op-new"));
        }
        assert!(!quarantine_unlock(&cleanup, "ws-01", "op-new"));
        assert!(!lock.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_registration_that_is_not_provably_ours_is_reported_and_kept() {
        let (base, common, admin) = setup("mismatch");
        let skipped = run(&pending(&admin, &common, "/some/other/place/.git"));
        assert_eq!(skipped.state, "skipped");
        let said = skipped.detail.unwrap();
        assert!(!said.contains("prune"), "{said}");
        assert!(said.contains("left alone"), "{said}");
        assert!(admin.exists());

        let expect = base.join("ws/w1/.git").to_string_lossy().into_owned();
        std::fs::write(admin.join("locked"), "").unwrap();
        let locked = run(&pending(&admin, &common, &expect));
        assert_eq!(locked.state, "skipped");
        let said = locked.detail.unwrap();
        assert!(
            !said.contains("worktree unlock") && !said.contains("prune") && said.contains("yours"),
            "{said}"
        );
        std::fs::write(admin.join("locked"), "ckpt 0123\n").unwrap();
        let ckpt_lock = run(&pending(&admin, &common, &expect));
        let said = ckpt_lock.detail.unwrap();
        assert!(
            !said.contains("not by ckpt") && said.contains("ckpt ws list"),
            "{said}"
        );
        assert!(admin.exists());

        // An entry that is not directly under <common>/worktrees.
        let outside = base.join("elsewhere");
        std::fs::create_dir_all(&outside).unwrap();
        let wrong = run(&pending(&outside, &common, &expect));
        assert_eq!(wrong.state, "skipped");
        assert!(outside.exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
