//! Deterministic destination claims at the last publication syscall.
#![cfg(any(target_os = "linux", target_os = "macos"))]
mod support;
use checkpoint_fs::backend::{self, DirEntryInfo, DirHandle, EntryMeta, HandleIdentity};
use checkpoint_fs::{PublishOptions, RootedDir};
use std::cell::Cell;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use support::TempDir;
thread_local! { static CLAIMED: Cell<bool> = const { Cell::new(false) }; }
struct RaceDir(backend::std_impl::StdDir);
impl RaceDir {
    fn claim(&self, name: &OsStr) -> io::Result<()> {
        assert_eq!(name, OsStr::new("racing"));
        let mut file = self.0.create_staging(name)?;
        file.write_all(b"concurrent user data")?;
        CLAIMED.with(|claimed| claimed.set(true));
        Ok(())
    }
}
impl DirHandle for RaceDir {
    fn open_root(path: &Path) -> io::Result<Self> {
        backend::std_impl::StdDir::open_root(path).map(RaceDir)
    }
    fn open_subdir(&self, name: &OsStr) -> io::Result<Self> {
        self.0.open_subdir(name).map(RaceDir)
    }
    fn open_subdir_no_xdev(&self, name: &OsStr) -> io::Result<Self> {
        self.0.open_subdir_no_xdev(name).map(RaceDir)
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
        dest_dir.claim(to)?;
        self.0.rename(from, &dest_dir.0, to)
    }
    fn rename_noreplace(&self, from: &OsStr, dest_dir: &Self, to: &OsStr) -> io::Result<()> {
        dest_dir.claim(to)?;
        self.0.rename_noreplace(from, &dest_dir.0, to)
    }
    fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        self.0.remove_file(name)
    }
    fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
        self.0.remove_dir(name)
    }
    fn create_symlink(&self, target: &OsStr, name: &OsStr) -> io::Result<()> {
        self.claim(name)?;
        self.0.create_symlink(target, name)
    }
    fn chmod(&self, name: &OsStr, mode: u32) -> io::Result<()> {
        self.0.chmod(name, mode)
    }

    fn sync_dir(&self) -> io::Result<bool> {
        self.0.sync_dir()
    }

    fn identity(&self) -> io::Result<HandleIdentity> {
        self.0.identity()
    }
}

#[test]
fn a_file_claimed_at_the_publish_syscall_is_preserved() {
    CLAIMED.with(|claimed| claimed.set(false));
    let dir = TempDir::new("publish-race");
    let root = RootedDir::<RaceDir>::open(dir.path()).unwrap();
    let result = root.durable_write_noreplace(
        "racing",
        b"replacement",
        Some(0o600),
        PublishOptions::ATOMIC_ONLY,
    );
    assert!(
        CLAIMED.with(Cell::get),
        "the concurrent claim must have happened"
    );
    assert_eq!(result.unwrap_err().code, "EEXIST");
    assert_eq!(
        std::fs::read(dir.path().join("racing")).unwrap(),
        b"concurrent user data"
    );
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        1,
        "failed staging is swept"
    );
}
#[test]
fn a_file_claimed_at_the_symlink_syscall_is_preserved() {
    CLAIMED.with(|claimed| claimed.set(false));
    let dir = TempDir::new("symlink-race");
    let root = RootedDir::<RaceDir>::open(dir.path()).unwrap();
    let result = root.create_symlink_noreplace("racing", "opaque-target");
    assert!(
        CLAIMED.with(Cell::get),
        "the concurrent claim must have happened"
    );
    assert_eq!(result.unwrap_err().code, "EEXIST");
    assert_eq!(
        std::fs::read(dir.path().join("racing")).unwrap(),
        b"concurrent user data"
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}
