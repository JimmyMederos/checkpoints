//! Held-directory relationships: [`RootedDir::ancestor_identities`] (a held
//! directory's ancestry, read by opening `..` from the handle, describes the
//! directory that was opened even after its path is renamed or replaced) and
//! [`RootedDir::open_child_root_across_mounts`] (held to the directory that
//! was inspected).
#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use checkpoint_fs::StdRootedDir;
use support::TempDir;

fn identity(path: &std::path::Path) -> checkpoint_fs::HandleIdentity {
    StdRootedDir::open(path).unwrap().identity()
}

#[test]
fn the_ancestry_names_every_parent_up_to_the_filesystem_root() {
    let base = TempDir::new("ancestry-chain");
    let deep = base.path().join("a").join("b");
    std::fs::create_dir_all(&deep).unwrap();
    let held = StdRootedDir::open(&deep).unwrap();
    let ancestors = held
        .ancestor_identities()
        .unwrap()
        .expect("unix opens `..`");
    assert_eq!(ancestors[0], identity(&base.path().join("a")));
    assert_eq!(ancestors[1], identity(base.path()));
    assert_eq!(
        *ancestors.last().unwrap(),
        identity(std::path::Path::new("/"))
    );
    assert!(!ancestors.contains(&held.identity()));
}

#[test]
fn the_ancestry_follows_the_held_directory_not_its_old_path() {
    let base = TempDir::new("ancestry-moved");
    let store = base.path().join("store");
    let inside = store.join("inside");
    std::fs::create_dir_all(&inside).unwrap();
    let outside = base.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let store_identity = identity(&store);
    let held = StdRootedDir::open(&inside).unwrap();
    // The held directory moves out of the store, and an unrelated directory
    // takes its old name: the ancestry describes where the held one now is.
    std::fs::rename(&inside, outside.join("inside")).unwrap();
    std::fs::create_dir(&inside).unwrap();
    let ancestors = held.ancestor_identities().unwrap().unwrap();
    assert_eq!(ancestors[0], identity(&outside));
    assert!(!ancestors.contains(&store_identity));
    // And the other way round: a directory moved into the store is inside it.
    let moved_in = StdRootedDir::open(&outside).unwrap();
    std::fs::rename(&outside, store.join("outside")).unwrap();
    let ancestors = moved_in.ancestor_identities().unwrap().unwrap();
    assert_eq!(ancestors[0], store_identity);
}

/// An ancestor the user may enter but not list (mode 0111): its identity is
/// still read, through a search-only open (Linux `O_PATH`, Darwin `O_SEARCH`).
#[test]
fn an_ancestor_that_cannot_be_listed_is_still_named() {
    use std::os::unix::fs::PermissionsExt;
    let base = TempDir::new("ancestry-0711");
    let gate = base.path().join("gate");
    let inside = gate.join("inside");
    std::fs::create_dir_all(&inside).unwrap();
    let gate_identity = identity(&gate);
    std::fs::set_permissions(&gate, std::fs::Permissions::from_mode(0o111)).unwrap();
    let held = StdRootedDir::open(&inside);
    let ancestors = held.as_ref().map(|h| h.ancestor_identities());
    std::fs::set_permissions(&gate, std::fs::Permissions::from_mode(0o755)).unwrap();
    let ancestors = ancestors.unwrap().unwrap().unwrap();
    assert_eq!(ancestors[0], gate_identity);
}

/// Entering a directory across a mount (init walking a path the caller
/// named) holds the open to the directory that was inspected: one put in
/// its place since refuses `fs/mount-boundary` and is not entered.
#[test]
fn entering_across_mounts_refuses_a_directory_swapped_in_after_inspection() {
    let base = TempDir::new("ancestry-across");
    std::fs::create_dir(base.path().join("store")).unwrap();
    let parent = StdRootedDir::open(base.path()).unwrap();
    let seen = identity(&base.path().join("store"));
    let entered = parent.open_child_root_across_mounts("store", seen).unwrap();
    assert_eq!(entered.identity(), seen);
    std::fs::rename(base.path().join("store"), base.path().join("old")).unwrap();
    std::fs::create_dir(base.path().join("store")).unwrap();
    let err = parent
        .open_child_root_across_mounts("store", seen)
        .err()
        .expect("a different directory refuses");
    assert_eq!(err.code, "fs/mount-boundary", "{}", err.message);
}

/// A backend that opens parents but cannot say which mount a directory is
/// on: the real root and a bind mount of it would look alike, so the walk
/// refuses rather than guess where the ancestry ends.
#[test]
fn without_a_mount_witness_the_ancestry_refuses() {
    use checkpoint_fs::backend::{self, DirEntryInfo, DirHandle, EntryMeta};
    use checkpoint_fs::RootedDir;
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io;
    use std::path::{Path, PathBuf};

    struct Untagged(backend::std_impl::StdDir);
    impl DirHandle for Untagged {
        fn open_root(path: &Path) -> io::Result<Self> {
            backend::std_impl::StdDir::open_root(path).map(Untagged)
        }
        fn open_subdir(&self, name: &OsStr) -> io::Result<Self> {
            self.0.open_subdir(name).map(Untagged)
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
        fn sync_dir(&self) -> io::Result<bool> {
            self.0.sync_dir()
        }
        fn identity(&self) -> io::Result<checkpoint_fs::HandleIdentity> {
            self.0.identity()
        }
        fn open_subdir_no_xdev(&self, name: &OsStr) -> io::Result<Self> {
            self.0.open_subdir_no_xdev(name).map(Untagged)
        }
        fn open_parent(&self) -> io::Result<Self> {
            self.0.open_parent().map(Untagged)
        }
        fn open_filesystem_root() -> io::Result<Self> {
            backend::std_impl::StdDir::open_filesystem_root().map(Untagged)
        }
        // mount_tag: the default, None.
    }

    let base = TempDir::new("ancestry-untagged");
    let held = RootedDir::<Untagged>::open(base.path()).unwrap();
    assert!(held.ancestor_identities().is_err());
    assert!(held.has_ancestor(identity(base.path())).is_err());
}
