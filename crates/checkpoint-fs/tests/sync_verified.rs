//! `RootedDir::sync_regular_file_verified`, driven directly: it flushes the
//! file only while the name still denotes the identity the caller verified,
//! and it retries through a write handle only when the filesystem refused to
//! flush through a read handle.

use checkpoint_fs::{PlatformRootedDir, SyncVerified};

fn root(tag: &str) -> checkpoint_testdir::TestDir {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "checkpoint-sync-verified-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(path.join("sub")).unwrap();
    checkpoint_testdir::TestDir::adopt(path)
}

fn id_of(path: &std::path::Path) -> checkpoint_fs::FileId {
    checkpoint_fs::file_id(&std::fs::File::open(path).unwrap()).unwrap()
}

#[test]
fn flushes_the_file_that_still_has_the_expected_identity() {
    let path = root("match");
    std::fs::write(path.join("top"), b"top").unwrap();
    std::fs::write(path.join("sub/nested"), b"nested").unwrap();
    let authority = PlatformRootedDir::open(&path).unwrap();
    for rel in ["top", "sub/nested"] {
        assert_eq!(
            authority
                .sync_regular_file_verified(rel, id_of(&path.join(rel)))
                .unwrap(),
            SyncVerified::Synced,
            "{rel}"
        );
    }
    // A read-only file is flushed in place too, and stays read-only.
    let readonly = path.join("readonly");
    std::fs::write(&readonly, b"read-only").unwrap();
    let mut perms = std::fs::metadata(&readonly).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&readonly, perms).unwrap();
    assert_eq!(
        authority
            .sync_regular_file_verified("readonly", id_of(&readonly))
            .unwrap(),
        SyncVerified::Synced
    );
    assert!(std::fs::metadata(&readonly)
        .unwrap()
        .permissions()
        .readonly());
    let mut perms = std::fs::metadata(&readonly).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    std::fs::set_permissions(&readonly, perms).unwrap();
    drop(authority);
    std::fs::remove_dir_all(&path).unwrap();
}

#[test]
fn reports_identity_changed_for_a_replaced_or_missing_file() {
    let path = root("changed");
    let target = path.join("target");
    std::fs::write(&target, b"original").unwrap();
    // Held open so its identity cannot be reused by the replacement.
    let original = std::fs::File::open(&target).unwrap();
    let original_id = checkpoint_fs::file_id(&original).unwrap();
    let authority = PlatformRootedDir::open(&path).unwrap();

    let replacement = path.join("replacement");
    std::fs::write(&replacement, b"original").unwrap();
    std::fs::rename(&replacement, &target).unwrap();
    assert_eq!(
        authority
            .sync_regular_file_verified("target", original_id)
            .unwrap(),
        SyncVerified::IdentityChanged,
        "a different file at the name is not the verified one"
    );

    std::fs::remove_file(&target).unwrap();
    assert_eq!(
        authority
            .sync_regular_file_verified("target", original_id)
            .unwrap(),
        SyncVerified::IdentityChanged,
        "a vanished name is not the verified file"
    );
    assert_eq!(
        authority
            .sync_regular_file_verified("missing/deeper", original_id)
            .unwrap(),
        SyncVerified::IdentityChanged,
        "a vanished parent is not the verified file"
    );
    drop(original);
    drop(authority);
    std::fs::remove_dir_all(&path).unwrap();
}

/// A backend whose read handles cannot be flushed: `open_file` hands out an
/// `O_PATH` descriptor to the same file, whose `fsync` fails with `EBADF`,
/// as on a filesystem that refuses `fsync` on a read-only descriptor. The
/// default `sync_file_verified` must then flush through a verified write
/// handle.
#[cfg(target_os = "linux")]
mod read_fsync_refused {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use checkpoint_fs::backend::{
        DirEntryInfo, DirHandle, EntryMeta, HandleIdentity, NameSemantics, ReplaceProbe,
    };
    use checkpoint_fs::{PlatformDir, RootedDir, SyncVerified};

    static WRITE_OPENS: AtomicUsize = AtomicUsize::new(0);

    struct PathOnlyReads(PlatformDir);

    fn path_only(file: &File) -> io::Result<File> {
        let fd = rustix::fs::openat(
            rustix::fs::CWD,
            format!("/proc/self/fd/{}", file.as_raw_fd()),
            rustix::fs::OFlags::PATH | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )?;
        Ok(File::from(fd))
    }

    impl DirHandle for PathOnlyReads {
        fn open_root(path: &Path) -> io::Result<Self> {
            PlatformDir::open_root(path).map(Self)
        }
        fn open_subdir(&self, name: &OsStr) -> io::Result<Self> {
            self.0.open_subdir(name).map(Self)
        }
        fn open_subdir_no_xdev(&self, name: &OsStr) -> io::Result<Self> {
            self.0.open_subdir_no_xdev(name).map(Self)
        }
        fn open_subdir_read(&self, name: &OsStr) -> io::Result<Self> {
            self.0.open_subdir_read(name).map(Self)
        }
        fn try_clone(&self) -> io::Result<Self> {
            self.0.try_clone().map(Self)
        }
        fn open_file(&self, name: &OsStr) -> io::Result<File> {
            path_only(&self.0.open_file(name)?)
        }
        fn open_file_write(&self, name: &OsStr) -> io::Result<File> {
            WRITE_OPENS.fetch_add(1, Ordering::SeqCst);
            self.0.open_file_write(name)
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
        fn rename_noreplace(&self, from: &OsStr, dest_dir: &Self, to: &OsStr) -> io::Result<()> {
            self.0.rename_noreplace(from, &dest_dir.0, to)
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
        fn identity(&self) -> io::Result<HandleIdentity> {
            self.0.identity()
        }
        fn probe_replace(&self, name: &OsStr) -> io::Result<Option<ReplaceProbe>> {
            self.0.probe_replace(name)
        }
        fn name_semantics(&self) -> NameSemantics {
            self.0.name_semantics()
        }
    }

    #[test]
    fn falls_back_to_a_verified_write_handle_when_read_fsync_is_refused() {
        let path = super::root("fallback");
        let target = path.join("target");
        std::fs::write(&target, b"flush me").unwrap();
        let id = super::id_of(&target);
        // The premise: this backend's read handle really cannot be flushed,
        // and the refusal is one that may retry through a write handle.
        let probe = path_only(&File::open(&target).unwrap()).unwrap();
        let refused = probe.sync_all().expect_err("O_PATH fsync must fail");
        assert!(
            checkpoint_fs::fsync_needs_write_handle(&refused),
            "{refused}"
        );
        drop(probe);

        let authority = RootedDir::<PathOnlyReads>::open(&path).unwrap();
        let before = WRITE_OPENS.load(Ordering::SeqCst);
        assert_eq!(
            authority.sync_regular_file_verified("target", id).unwrap(),
            SyncVerified::Synced
        );
        assert_eq!(
            WRITE_OPENS.load(Ordering::SeqCst) - before,
            1,
            "the flush must go through exactly one verified write handle"
        );

        // The write handle is verified too: a file swapped in after the read
        // handle's check is not flushed in the verified file's name. (Here
        // the swap happens before the call, so the read check catches it and
        // no write handle is opened.)
        let held = File::open(&target).unwrap();
        std::fs::write(path.join("swap"), b"other").unwrap();
        std::fs::rename(path.join("swap"), &target).unwrap();
        let before = WRITE_OPENS.load(Ordering::SeqCst);
        assert_eq!(
            authority.sync_regular_file_verified("target", id).unwrap(),
            SyncVerified::IdentityChanged
        );
        assert_eq!(WRITE_OPENS.load(Ordering::SeqCst), before);
        drop(held);
        drop(authority);
        std::fs::remove_dir_all(&path).unwrap();
    }
}
