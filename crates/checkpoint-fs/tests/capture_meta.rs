//! Hostile tests for the capture additions to checkpoint-fs
//! (`SpecialKind`, `EntryMeta::{mode, special}`, `RootedDir::symlink_target`,
//! `RootedDir::open_regular_file`, backend `read_link`).
//!
//! These are the "hostile tests" that license the additive change: mode bits
//! must be OBSERVED MASKED, special files must be NAMED, links must be read
//! VERBATIM (targets escaping the root are data, never followed), and
//! `open_regular_file` must type-check on both lstat AND the returned handle.
//! Disposable temp roots only.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_fs::{EntryKind, SpecialKind, StdRootedDir, MODE_MASK};
use std::os::unix::fs::PermissionsExt;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(std::env::temp_dir()).unwrap();
        let path = std::env::temp_dir().join(format!(
            "ckpt-fs-capture-meta-{label}-{}-{}",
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

#[test]
fn mode_is_observed_masked_and_carries_setuid() {
    let base = TempDir::new("mode");
    let file = base.path().join("script.sh");
    std::fs::write(&file, b"#!/bin/sh\n").unwrap();
    // Bits outside MODE_MASK (the 0o120000 file-type vocabulary) must be
    // stripped by the fs layer; setuid/setgid/sticky survive observation.
    std::fs::set_permissions(&file, PermissionsExt::from_mode(0o1004755)).unwrap();
    let root = StdRootedDir::open(base.path()).unwrap();
    let meta = root.metadata("script.sh").unwrap().unwrap();
    assert_eq!(meta.kind, EntryKind::File);
    assert_eq!(meta.mode, Some(0o4755), "mode must be masked with 0o7777");
}

#[test]
fn mode_defaults_are_observable_for_plain_files() {
    let base = TempDir::new("mode-plain");
    std::fs::write(base.path().join("plain.txt"), b"x").unwrap();
    let root = StdRootedDir::open(base.path()).unwrap();
    let meta = root.metadata("plain.txt").unwrap().unwrap();
    let mode = meta.mode.expect("linux can observe modes");
    assert_eq!(mode & MODE_MASK, mode, "observed mode already within mask");
    assert_eq!(
        mode & 0o111,
        0,
        "freshly written file starts non-executable"
    );
}

#[test]
fn socket_is_named_and_classified_special() {
    let base = TempDir::new("socket");
    let sock = base.path().join("agent.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let root = StdRootedDir::open(base.path()).unwrap();
    let meta = root.metadata("agent.sock").unwrap().unwrap();
    assert_eq!(meta.kind, EntryKind::Other);
    assert_eq!(meta.special, Some(SpecialKind::Socket));
    assert_eq!(meta.special.unwrap().describe(), "socket");
}

#[test]
fn fifo_is_named_and_classified_special() {
    let base = TempDir::new("fifo");
    let fifo = base.path().join("pipe");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo should be spawnable on linux");
    assert!(status.success(), "mkfifo failed: {status}");
    let root = StdRootedDir::open(base.path()).unwrap();
    let meta = root.metadata("pipe").unwrap().unwrap();
    assert_eq!(meta.kind, EntryKind::Other);
    assert_eq!(meta.special, Some(SpecialKind::Fifo));
    assert_eq!(meta.special.unwrap().describe(), "fifo");
}

#[test]
fn regular_file_has_no_special_kind() {
    let base = TempDir::new("no-special");
    std::fs::write(base.path().join("f"), b"x").unwrap();
    let root = StdRootedDir::open(base.path()).unwrap();
    let meta = root.metadata("f").unwrap().unwrap();
    assert_eq!(meta.special, None);
}

#[test]
fn symlink_target_is_verbatim_even_when_it_escapes_the_root() {
    let base = TempDir::new("link-target");
    // A victim OUTSIDE the temp root entirely.
    std::fs::create_dir_all(std::env::temp_dir()).unwrap();
    let outside = std::env::temp_dir().join(format!(
        "ckpt-fs-capture-meta-outside-{}.txt",
        std::process::id()
    ));
    std::fs::write(&outside, b"secret").unwrap();
    let _outside_guard = checkpoint_testdir::TestDir::adopt(&outside);
    std::os::unix::fs::symlink(&outside, base.path().join("escapes")).unwrap();
    std::os::unix::fs::symlink("relative-sibling", base.path().join("inside")).unwrap();

    let root = StdRootedDir::open(base.path()).unwrap();
    // The escaping target comes back AS DATA — never resolved, never read.
    assert_eq!(
        root.symlink_target("escapes").unwrap().as_deref(),
        Some(outside.to_str().unwrap())
    );
    assert_eq!(
        root.symlink_target("inside").unwrap().as_deref(),
        Some("relative-sibling")
    );
    // The target's bytes were never touched by anything here; prove the file
    // still belongs to its owner and clean up.
    assert_eq!(std::fs::read(&outside).unwrap(), b"secret");
    let _ = std::fs::remove_file(&outside);

    assert_eq!(root.symlink_target("absent").unwrap(), None);
}

#[test]
fn open_regular_file_opens_reads_and_refuses_other_kinds_typed() {
    let base = TempDir::new("open-regular");
    std::fs::write(base.path().join("f.txt"), b"bytes").unwrap();
    std::fs::create_dir(base.path().join("d")).unwrap();
    std::os::unix::fs::symlink("f.txt", base.path().join("l")).unwrap();

    let root = StdRootedDir::open(base.path()).unwrap();

    let mut file = root.open_regular_file("f.txt").unwrap().unwrap();
    use std::io::Read;
    let mut contents = String::new();
    file.read_to_string(&mut contents).unwrap();
    assert_eq!(contents, "bytes");

    // Absent is an answer (C8).
    assert!(root.open_regular_file("absent.txt").unwrap().is_none());

    // Directory at the name: typed mismatch, never an fd.
    let err = root.open_regular_file("d").unwrap_err();
    assert_eq!(err.code, "fs/type-mismatch", "{err}");
    // Symlink at the name: refused BEFORE any resolution of the target (C3).
    let err = root.open_regular_file("l").unwrap_err();
    assert_eq!(err.code, "fs/type-mismatch", "{err}");

    // A FIFO where a regular file was expected: the lstat classification
    // refuses it before the O_NONBLOCK open could even matter.
    let status = std::process::Command::new("mkfifo")
        .arg(base.path().join("pipe"))
        .status()
        .expect("mkfifo should be spawnable on linux");
    assert!(status.success(), "mkfifo failed: {status}");
    let err = root.open_regular_file("pipe").unwrap_err();
    assert_eq!(err.code, "fs/type-mismatch", "{err}");
}

#[test]
fn symlink_through_a_parent_component_never_resolves() {
    // dir_link -> elsewhere; opening THROUGH the link component must refuse,
    // because walk_parent opens every component no-follow.
    let base = TempDir::new("parent-link");
    std::fs::create_dir(base.path().join("elsewhere")).unwrap();
    std::fs::write(base.path().join("elsewhere/f"), b"x").unwrap();
    std::os::unix::fs::symlink("elsewhere", base.path().join("dir_link")).unwrap();

    let root = StdRootedDir::open(base.path()).unwrap();
    let err = root.open_regular_file("dir_link/f").unwrap_err();
    assert_eq!(err.code, "fs/type-mismatch", "{err}");
    let err = root.metadata("dir_link/f").unwrap_err();
    assert_eq!(err.code, "fs/type-mismatch", "{err}");
}
