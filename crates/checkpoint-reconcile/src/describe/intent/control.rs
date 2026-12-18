//! Store-relative access to the restore control directory.

use checkpoint_format::CheckpointError;
use checkpoint_fs::{validate_rel_path, PlatformRootedDir};

pub(crate) fn open_control_at(
    store: &PlatformRootedDir,
    relative: &str,
) -> Result<PlatformRootedDir, CheckpointError> {
    let components = validate_rel_path(relative)?;
    let mut dir = store.try_clone()?;
    for name in components {
        dir.ensure_dir_all(&name)?;
        let child = dir.open_child_root(&name)?;
        // An existing child can be left by a failed sync. Persist its entry
        // through the held parent before descending on this attempt too.
        dir.sync_held_directory()?;
        dir = child;
    }
    Ok(dir)
}

#[cfg(target_os = "macos")]
pub(crate) fn inspect_control_at(
    store: &PlatformRootedDir,
    relative: &str,
) -> std::io::Result<super::RestoreInspection> {
    let io_error = |error: CheckpointError| std::io::Error::other(error.to_string());
    let components = validate_rel_path(relative).map_err(io_error)?;
    let mut dir = store.try_clone().map_err(io_error)?;
    for name in components {
        dir = match dir.open_child_root_read(&name) {
            Ok(child) => child,
            Err(error) if error.code == "ENOENT" => return Ok(super::RestoreInspection::None),
            Err(error) => return Err(io_error(error)),
        };
    }
    super::inspect_intent_at(&dir)
}

#[cfg(all(test, unix))]
#[test]
fn store_relative_control_accepts_aliases_above_the_store_and_refuses_links_below() {
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            // waits: no, this is a test.
            let _ = checkpoint_testdir::remove_tree(&self.0);
        }
    }
    let scratch = Scratch(std::env::temp_dir().join(format!(
        "ckpt-control-anchor-{}-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        NEXT.fetch_add(1, Ordering::Relaxed),
    )));
    let real = scratch.0.join("real");
    let alias = scratch.0.join("alias");
    let outside = scratch.0.join("outside");
    let real_store = real.join("store");
    std::fs::create_dir_all(&real_store).unwrap();
    std::fs::create_dir(&outside).unwrap();
    symlink(&real, &alias).unwrap();

    let aliased_store = PlatformRootedDir::open(&alias.join("store")).unwrap();
    let control = open_control_at(&aliased_store, "restore").unwrap();
    assert_eq!(
        control.identity(),
        PlatformRootedDir::open(&real_store.join("restore"))
            .unwrap()
            .identity()
    );

    let canonical_store = PlatformRootedDir::open(&real_store).unwrap();
    symlink(&outside, real_store.join("outer")).unwrap();
    let alias_control = alias.join("store/outer/restore");
    assert!(open_control_at(&canonical_store, alias_control.to_str().unwrap()).is_err());
    assert!(open_control_at(&canonical_store, "outer/restore").is_err());
    assert!(!outside.join("restore").exists());
}
