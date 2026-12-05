//! The pre-`complete` barrier syncs through the descriptor the authority
//! was opened with (docs/HAZARDS.md H132).
//!
//! `syncfs(2)` reports a writeback error through
//! `errseq_check_and_advance(&sb->s_wb_err, &file->f_sb_err)`, and a file's
//! `f_sb_err` is sampled when it is OPENED. A descriptor opened after the
//! restore's writes (the old `root_handle_clone()`, a fresh `openat(".")`)
//! never sees an EIO or ENOSPC those writes met: `syncfs` returns 0 and the
//! restore records `complete` over bytes that never reached the disk. The
//! fault itself needs a failing block device; this pins the structural fact
//! instead: the handle `sync_filesystem` acts on is the one opened before any
//! write, never one opened since.

#![cfg(target_os = "linux")]

mod support;

use std::cell::Cell;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use checkpoint_fs::backend::{self, DirEntryInfo, DirHandle, EntryMeta, HandleIdentity};
use checkpoint_fs::{PublishOptions, RootedDir};
use support::TempDir;

thread_local! {
    /// Order of every directory descriptor this thread opened.
    static OPENED: Cell<u64> = const { Cell::new(0) };
    /// The order of the descriptor `sync_filesystem` last ran on.
    static SYNCED_ON: Cell<Option<u64>> = const { Cell::new(None) };
}

fn next() -> u64 {
    OPENED.with(|n| {
        n.set(n.get() + 1);
        n.get()
    })
}

/// The std backend, each handle stamped with when it was opened.
struct StampedDir {
    inner: backend::std_impl::StdDir,
    opened: u64,
}

impl StampedDir {
    fn wrap(inner: backend::std_impl::StdDir) -> Self {
        StampedDir {
            inner,
            opened: next(),
        }
    }
}

impl DirHandle for StampedDir {
    fn open_root(path: &Path) -> io::Result<Self> {
        backend::std_impl::StdDir::open_root(path).map(StampedDir::wrap)
    }
    fn open_subdir(&self, name: &OsStr) -> io::Result<Self> {
        self.inner.open_subdir(name).map(StampedDir::wrap)
    }
    fn open_subdir_no_xdev(&self, name: &OsStr) -> io::Result<Self> {
        self.inner.open_subdir_no_xdev(name).map(StampedDir::wrap)
    }
    fn open_file(&self, name: &OsStr) -> io::Result<File> {
        self.inner.open_file(name)
    }
    fn symlink_metadata(&self, name: &OsStr) -> io::Result<EntryMeta> {
        self.inner.symlink_metadata(name)
    }
    fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
        self.inner.read_link(name)
    }
    fn entries(&self) -> io::Result<Vec<DirEntryInfo>> {
        self.inner.entries()
    }
    fn create_dir(&self, name: &OsStr) -> io::Result<()> {
        self.inner.create_dir(name)
    }
    fn create_staging(&self, name: &OsStr) -> io::Result<File> {
        self.inner.create_staging(name)
    }
    fn rename(&self, from: &OsStr, dest_dir: &Self, to: &OsStr) -> io::Result<()> {
        self.inner.rename(from, &dest_dir.inner, to)
    }
    fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        self.inner.remove_file(name)
    }
    fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
        self.inner.remove_dir(name)
    }
    fn create_symlink(&self, target: &OsStr, name: &OsStr) -> io::Result<()> {
        self.inner.create_symlink(target, name)
    }
    fn chmod(&self, name: &OsStr, mode: u32) -> io::Result<()> {
        self.inner.chmod(name, mode)
    }
    fn sync_dir(&self) -> io::Result<bool> {
        self.inner.sync_dir()
    }
    fn sync_filesystem(&self) -> io::Result<bool> {
        SYNCED_ON.with(|s| s.set(Some(self.opened)));
        self.inner.sync_filesystem()
    }
    fn identity(&self) -> io::Result<HandleIdentity> {
        self.inner.identity()
    }
}

#[test]
fn the_barrier_syncs_the_descriptor_opened_before_the_writes() {
    let base = TempDir::new("syncfs-handle");
    let before_open = OPENED.with(Cell::get);
    let root = RootedDir::<StampedDir>::open(base.path()).unwrap();
    let opened_by_open = OPENED.with(Cell::get);
    assert!(opened_by_open > before_open, "open stamped a handle");

    // The restore's writes: every handle they open comes later.
    for name in ["a.txt", "sub/b.txt", "sub/deeper/c.txt"] {
        root.durable_write(name, b"restored bytes", PublishOptions::ATOMIC_ONLY)
            .unwrap();
    }
    let after_writes = OPENED.with(Cell::get);
    assert!(after_writes > opened_by_open, "the writes opened handles");

    assert!(root.sync_filesystem().unwrap(), "syncfs ran");
    let synced_on = SYNCED_ON
        .with(Cell::get)
        .expect("sync_filesystem reached the backend");
    assert!(
        synced_on > before_open && synced_on <= opened_by_open,
        "syncfs ran on descriptor #{synced_on}, opened after the writes \
         (open stamped #{}..=#{opened_by_open}, the writes up to #{after_writes}): \
         a writeback error those writes met would not be reported",
        before_open + 1
    );
}
