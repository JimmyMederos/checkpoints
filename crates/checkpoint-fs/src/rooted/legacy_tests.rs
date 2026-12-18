//! The older protocol, for a filesystem that cannot rename without replacing
//! (`displace.rs`, `Displaced::Unsupported`). Such a filesystem is not
//! available to a test, so the answer is forced on the calling thread; the
//! protocol it falls back to must still look, refuse, and not remove a file
//! that is not the one it looked at.
#![cfg(test)]

use std::path::{Path, PathBuf};

use super::displace::FORCE_UNSUPPORTED;
use crate::{Existing, PlatformRootedDir, PublishOptions};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(std::env::temp_dir()).unwrap();
        let path = std::env::temp_dir().join(format!(
            "ckpt-fs-legacy-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        TempDir(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

/// Forces the fallback on this thread for as long as it lives.
struct Forced;
impl Forced {
    fn new() -> Self {
        FORCE_UNSUPPORTED.with(|f| f.set(true));
        Forced
    }
}
impl Drop for Forced {
    fn drop(&mut self) {
        FORCE_UNSUPPORTED.with(|f| f.set(false));
    }
}

fn refuse(_: Existing<'_>) -> Result<(), checkpoint_format::CheckpointError> {
    Err(checkpoint_format::error::refusal(
        "test/refused",
        "no",
        checkpoint_format::JsonObject::new(),
    ))
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn the_fallback_removes_what_the_guard_accepts_and_leaves_what_it_refuses() {
    let _forced = Forced::new();
    let dir = TempDir::new("remove");
    std::fs::write(dir.path().join("f.txt"), b"keep me").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let error = root
        .remove_entry_no_xdev_guarded("f.txt", &refuse)
        .unwrap_err();
    assert_eq!(error.code, "test/refused");
    assert_eq!(std::fs::read(dir.path().join("f.txt")).unwrap(), b"keep me");
    root.remove_entry_no_xdev_guarded("f.txt", &|existing| {
        assert!(matches!(existing, Existing::File(_)));
        Ok(())
    })
    .unwrap();
    assert!(names(dir.path()).is_empty());
    // Absent is shown as absent.
    let seen = std::cell::Cell::new(false);
    root.remove_entry_no_xdev_guarded("f.txt", &|existing| {
        seen.set(matches!(existing, Existing::Absent));
        Ok(())
    })
    .unwrap();
    assert!(seen.get());
}

/// The name is swapped for another file after the guard accepted. Windows
/// removes the file the guard looked at (by its handle) and the impostor
/// stays; elsewhere the name is checked to still be that file just before the
/// unlink, and the removal is refused.
#[test]
fn the_fallback_never_removes_a_file_that_took_the_name_after_the_look() {
    let _forced = Forced::new();
    let dir = TempDir::new("swap");
    std::fs::write(dir.path().join("f.txt"), b"original").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let path = dir.path().to_path_buf();
    let result = root.remove_entry_no_xdev_guarded("f.txt", &|_| {
        std::fs::rename(path.join("f.txt"), path.join("moved.txt")).unwrap();
        std::fs::write(path.join("f.txt"), b"impostor").unwrap();
        Ok(())
    });
    assert_eq!(
        std::fs::read(dir.path().join("f.txt")).unwrap(),
        b"impostor",
        "the file that took the name must survive"
    );
    if cfg!(windows) {
        result.unwrap();
        assert!(!dir.path().join("moved.txt").exists());
    } else {
        assert_eq!(result.unwrap_err().code, "fs/file-identity-changed");
        assert_eq!(
            std::fs::read(dir.path().join("moved.txt")).unwrap(),
            b"original"
        );
    }
}

#[test]
fn the_fallback_replaces_what_the_guard_accepts_and_leaves_what_it_refuses() {
    let _forced = Forced::new();
    let dir = TempDir::new("replace");
    std::fs::write(dir.path().join("f.txt"), b"edited by hand").unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let error = root
        .durable_write_replacing(
            "f.txt",
            b"restored",
            None,
            PublishOptions::ATOMIC_ONLY,
            &refuse,
        )
        .unwrap_err();
    assert_eq!(error.code, "test/refused");
    assert_eq!(
        std::fs::read(dir.path().join("f.txt")).unwrap(),
        b"edited by hand"
    );
    assert_eq!(names(dir.path()), ["f.txt"], "the staging file is swept");
    root.durable_write_replacing(
        "f.txt",
        b"restored",
        None,
        PublishOptions::ATOMIC_ONLY,
        &|existing| {
            assert!(matches!(existing, Existing::File(_)));
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(
        std::fs::read(dir.path().join("f.txt")).unwrap(),
        b"restored"
    );
    assert_eq!(names(dir.path()), ["f.txt"]);
    // Nothing there yet: shown as absent, and created.
    root.durable_write_replacing(
        "new.txt",
        b"fresh",
        None,
        PublishOptions::ATOMIC_ONLY,
        &|existing| {
            assert!(matches!(existing, Existing::Absent));
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(std::fs::read(dir.path().join("new.txt")).unwrap(), b"fresh");
}

#[cfg(unix)]
#[test]
fn the_fallback_replaces_a_link_only_if_the_guard_accepts() {
    let _forced = Forced::new();
    let dir = TempDir::new("link");
    std::os::unix::fs::symlink("somewhere", dir.path().join("ln")).unwrap();
    let root = PlatformRootedDir::open(dir.path()).unwrap();
    let error = root
        .create_symlink_replacing("ln", "other", &refuse)
        .unwrap_err();
    assert_eq!(error.code, "test/refused");
    assert_eq!(
        std::fs::read_link(dir.path().join("ln")).unwrap().to_str(),
        Some("somewhere")
    );
    root.create_symlink_replacing("ln", "other", &|existing| {
        assert!(matches!(existing, Existing::Link(Some("somewhere"))));
        Ok(())
    })
    .unwrap();
    assert_eq!(
        std::fs::read_link(dir.path().join("ln")).unwrap().to_str(),
        Some("other")
    );
}
