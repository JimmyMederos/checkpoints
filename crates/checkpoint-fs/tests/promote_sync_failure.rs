//! Destination-directory fsync failure propagation.
//!
//! Killing test for the `M5` mutation
//! ("swallow sync_dir error").
//!
//! [`StagedPublication::promote`] fsyncs the destination directory it
//! renamed INTO and PROPAGATES the typed error (R5): a durability barrier
//! that failed is never reported as a success receipt. The fault is
//! injected with a custom [`DirHandle`] test double that delegates every
//! operation to the real std backend except `sync_dir`, which fails —
//! following the backend-parameterization convention of the torture suite
//! ([`checkpoint_fs::RootedDir`] is generic over `DirHandle`). Staging
//! never calls `sync_dir` (the staged FILE is synced via its own fd), so a
//! double that always fails fails ONLY on the promotion path.
//!
//! Assertions pin the atomicity fact: the rename already happened, so the
//! object IS at its address when the refusal surfaces — the caller gets NO
//! receipt for it and tmp/ holds no leftovers. Under the mutation the error
//! is swallowed and promote returns Ok; the test turns RED.
//!
//! Platform: the std backend exists on Linux only (`std_impl`), where
//! `sync_dir` is a real POSIX fsync answering `Ok(true)` — win32's honest
//! `Ok(false)` no-op lives in the Windows backend and is out of scope here.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use checkpoint_fs::backend::{self, DirEntryInfo, DirHandle, EntryMeta, HandleIdentity};
use checkpoint_fs::{PublishOptions, RootedDir};
use support::TempDir;

/// The std backend with a destination-directory fsync that always fails.
/// Everything else delegates verbatim to [`backend::std_impl::StdDir`].
struct FailSyncDir(backend::std_impl::StdDir);

impl DirHandle for FailSyncDir {
    fn open_root(path: &Path) -> io::Result<Self> {
        backend::std_impl::StdDir::open_root(path).map(FailSyncDir)
    }
    fn open_subdir(&self, name: &OsStr) -> io::Result<Self> {
        self.0.open_subdir(name).map(FailSyncDir)
    }
    // On macOS every authority refuses to cross a mount, so its opens come
    // here (UNPRIVILEGED_MOUNTS).
    fn open_subdir_no_xdev(&self, name: &OsStr) -> io::Result<Self> {
        self.0.open_subdir_no_xdev(name).map(FailSyncDir)
    }
    fn open_file(&self, name: &OsStr) -> io::Result<File> {
        self.0.open_file(name)
    }
    fn symlink_metadata(&self, name: &OsStr) -> io::Result<EntryMeta> {
        self.0.symlink_metadata(name)
    }
    fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
        self.0.read_link(name)
    }
    fn entries(&self) -> io::Result<Vec<DirEntryInfo>> {
        self.0.entries()
    }
    fn create_dir(&self, name: &OsStr) -> io::Result<()> {
        self.0.create_dir(name)
    }
    fn create_staging(&self, name: &OsStr) -> io::Result<File> {
        self.0.create_staging(name)
    }
    fn rename(&self, from: &OsStr, dest_dir: &Self, to: &OsStr) -> io::Result<()> {
        self.0.rename(from, &dest_dir.0, to)
    }
    fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        self.0.remove_file(name)
    }
    fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
        self.0.remove_dir(name)
    }
    fn create_symlink(&self, target: &OsStr, name: &OsStr) -> io::Result<()> {
        self.0.create_symlink(target, name)
    }
    fn chmod(&self, name: &OsStr, mode: u32) -> io::Result<()> {
        self.0.chmod(name, mode)
    }

    /// THE FAULT: the directory fsync always fails, with an honest OS-sourced
    /// EIO so the typed error carries the errno spelling ("EIO", C8).
    fn sync_dir(&self) -> io::Result<bool> {
        Err(io::Error::from_raw_os_error(5)) // EIO
    }

    fn identity(&self) -> io::Result<HandleIdentity> {
        self.0.identity()
    }
}

#[test]
fn destination_sync_failure_propagates_typed_after_the_rename_completed() {
    let base = TempDir::new("promote-sync-fail");
    // Pre-create the destination shard so mkdir-time parent syncing does not
    // stop the promotion before the rename under test.
    std::fs::create_dir_all(base.path().join("objects/2c")).unwrap();
    let root = RootedDir::<FailSyncDir>::open(base.path()).unwrap();

    // Positive control at the primitive level: staging does NOT touch
    // sync_dir, so staging succeeds even on the failing double.
    let staged = root
        .stage_publication("tmp", "blob", b"durable bytes", PublishOptions::DURABLE)
        .unwrap();

    // The promotion path hits the failing dir-fsync and must refuse TYPED,
    // never swallow into Ok.
    let err = staged
        .promote("objects/2c", "deadbeef", PublishOptions::DURABLE)
        .unwrap_err();
    assert_eq!(err.code, "EIO", "{err}");

    // ATOMICITY FACT (documented): fsync happens AFTER the rename, so the
    // object IS at its address. The caller simply holds no receipt for it —
    // a death here is durability-equivalent to success minus the paper.
    assert_eq!(
        std::fs::read(base.path().join("objects/2c/deadbeef")).unwrap(),
        b"durable bytes"
    );

    // No staging leftover: the rename consumed the name, and the failure
    // sweep's unlink through authority was a harmless ENOENT.
    let leftovers: Vec<String> = std::fs::read_dir(base.path().join("tmp"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    // Control: with fsync off (ATOMIC_ONLY) the same double promotes fine —
    // proving the refusal above comes from the sync arm and nothing else.
    let root_ok = RootedDir::<FailSyncDir>::open(base.path()).unwrap();
    let staged = root_ok
        .stage_publication("tmp2", "blob", b"atomic bytes", PublishOptions::ATOMIC_ONLY)
        .unwrap();
    staged
        .promote("objects/2d", "cafebabe", PublishOptions::ATOMIC_ONLY)
        .unwrap();
    assert_eq!(
        std::fs::read(base.path().join("objects/2d/cafebabe")).unwrap(),
        b"atomic bytes"
    );
}

#[test]
fn a_backend_without_atomic_no_replace_refuses_instead_of_falling_back_to_rename() {
    let dir = TempDir::new("no-replace-unavailable");
    std::fs::write(dir.path().join("occupied"), b"preserve").unwrap();
    // This double intentionally has no rename_noreplace implementation;
    // its ordinary rename would replace the file if used as a fallback.
    let root = RootedDir::<FailSyncDir>::open(dir.path()).unwrap();
    let error = root
        .durable_write_noreplace("occupied", b"clobber", None, PublishOptions::ATOMIC_ONLY)
        .unwrap_err();
    assert_eq!(error.kind, checkpoint_format::ErrorKind::Io);
    assert!(
        error.message.contains("rename without replacing"),
        "{error}"
    );
    assert_eq!(
        std::fs::read(dir.path().join("occupied")).unwrap(),
        b"preserve"
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}
