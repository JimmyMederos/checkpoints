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
//! - it is not locked.
//!
//! Anything else is reported (`skipped`, with why and the command to run)
//! and never forced. The entry is removed through the same handle-relative
//! machinery as the tree.

use std::path::{Path, PathBuf};

use checkpoint_fs::PlatformRootedDir;

use super::delete::remove_contents;
use crate::registry::VcsCleanup;

fn finished(cleanup: &VcsCleanup, state: &str, detail: impl Into<String>) -> VcsCleanup {
    VcsCleanup {
        state: state.to_string(),
        detail: Some(detail.into()),
        ..cleanup.clone()
    }
}

/// `<parent resolved>/<name>/.git` for a `.git` path whose tree no longer
/// exists, so it compares with a path that was resolved while it did.
fn normalized(dotgit: &str) -> PathBuf {
    let path = Path::new(dotgit);
    let resolved = (|| {
        let tree = path.parent()?;
        let parent = std::fs::canonicalize(tree.parent()?).ok()?;
        Some(parent.join(tree.file_name()?).join(path.file_name()?))
    })();
    resolved.unwrap_or_else(|| path.to_path_buf())
}

/// Remove the recorded worktree registration. Idempotent: an entry that is
/// already gone is `done`. Never an error: the outcome is data.
pub fn run(cleanup: &VcsCleanup) -> VcsCleanup {
    if cleanup.state != "pending" {
        return cleanup.clone();
    }
    if cleanup.kind != "git-worktree" {
        return finished(cleanup, "skipped", "an unknown kind of cleanup");
    }
    let admin = Path::new(&cleanup.admin_dir);
    let worktrees = Path::new(&cleanup.common_dir).join("worktrees");
    let Some(name) = admin.file_name().and_then(|n| n.to_str()) else {
        return finished(cleanup, "skipped", "the recorded entry has no name");
    };
    if admin.parent() != Some(worktrees.as_path()) {
        return finished(
            cleanup,
            "skipped",
            format!(
                "{} is not directly under {}",
                admin.display(),
                worktrees.display()
            ),
        );
    }
    match std::fs::symlink_metadata(admin) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return finished(cleanup, "skipped", "the entry is not a directory"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return finished(cleanup, "done", "the registration was already gone");
        }
        Err(err) => {
            return finished(
                cleanup,
                "skipped",
                format!("cannot inspect the entry: {err}"),
            );
        }
    }
    let prune_hint = format!("run `git -C {} worktree prune`", cleanup.common_dir);
    let said = match std::fs::read_to_string(admin.join("gitdir")) {
        Ok(text) => text.trim().to_string(),
        Err(err) => {
            return finished(
                cleanup,
                "skipped",
                format!("cannot read its gitdir file ({err}); {prune_hint}"),
            );
        }
    };
    if normalized(&said) != normalized(&cleanup.gitdir_expect) {
        return finished(
            cleanup,
            "skipped",
            format!(
                "its gitdir names {said}, not {}; {prune_hint}",
                cleanup.gitdir_expect
            ),
        );
    }
    if std::fs::symlink_metadata(admin.join("locked")).is_ok() {
        return finished(
            cleanup,
            "skipped",
            format!("the worktree is locked; unlock it, then {prune_hint}"),
        );
    }
    let removal = (|| -> Result<(), checkpoint_format::CheckpointError> {
        let parent = PlatformRootedDir::open(&worktrees)?;
        let entry = parent.open_child_root(name)?;
        remove_contents(&entry, &mut |_| {})?;
        drop(entry);
        parent.remove_empty_dir(name)
    })();
    match removal {
        Ok(()) => finished(cleanup, "done", "removed the worktree registration"),
        Err(err) => finished(
            cleanup,
            "skipped",
            format!(
                "removing the registration failed ({}); {prune_hint}",
                err.message
            ),
        ),
    }
}

#[cfg(all(test, unix))]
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

    fn setup(label: &str) -> (PathBuf, PathBuf, PathBuf) {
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
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn a_registration_that_is_not_provably_ours_is_reported_and_kept() {
        let (base, common, admin) = setup("mismatch");
        let skipped = run(&pending(&admin, &common, "/some/other/place/.git"));
        assert_eq!(skipped.state, "skipped");
        assert!(skipped.detail.unwrap().contains("worktree prune"));
        assert!(admin.exists());

        let expect = base.join("ws/w1/.git").to_string_lossy().into_owned();
        std::fs::write(admin.join("locked"), "").unwrap();
        let locked = run(&pending(&admin, &common, &expect));
        assert_eq!(locked.state, "skipped");
        assert!(admin.exists());

        // An entry that is not directly under <common>/worktrees.
        let outside = base.join("elsewhere");
        std::fs::create_dir_all(&outside).unwrap();
        let wrong = run(&pending(&outside, &common, &expect));
        assert_eq!(wrong.state, "skipped");
        assert!(outside.exists());
        let _ = std::fs::remove_dir_all(base);
    }
}
