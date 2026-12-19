//! cap-std containment backend (a comparison backend, not used in production; see docs/DEPENDENCY_POLICY.md).
//!
//! What cap-std 3.4.6 actually guarantees on THIS platform (Linux 7.0,
//! openat2 present), from the vendored source:
//!
//! - Every `Dir` operation resolves beneath the handle via
//!   `openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)`
//!   (cap-primitives-3.4.6/src/rustix/linux/fs/open_impl.rs:91-98); on
//!   ENOSYS/EPERM it falls back to a per-component manual open loop with
//!   `O_NOFOLLOW` (src/fs/manually/open.rs). Containment is kernel-enforced
//!   on this kernel.
//! - cap-std follows contained symlinks by default. Set the typed
//!   `FollowSymlinks::No` option for terminal opens. This works both with
//!   openat2 and with the component walk, which can follow a link after an
//!   `ELOOP` when only the raw flag was set.
//! - `Dir` has no fsync method. Directory sync reopens the held directory
//!   through procfs so it works with cap-std's `O_PATH` handles.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use cap_primitives::fs::FollowSymlinks;
use cap_std::fs::{Dir, MetadataExt as CapMetadataExt, OpenOptions, OpenOptionsExt};
use rustix::fs::OFlags;
use rustix::io::{retry_on_intr, Errno};

use super::{DirEntryInfo, DirHandle, EntryKind, EntryMeta, HandleIdentity};

fn nofollow_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options._cap_fs_ext_follow(FollowSymlinks::No);
    options
}

/// A directory handle pinned by cap-std.
pub struct CapDir {
    dir: Dir,
}

fn kind_of(ft: cap_std::fs::FileType) -> EntryKind {
    if ft.is_file() {
        EntryKind::File
    } else if ft.is_dir() {
        EntryKind::Dir
    } else if ft.is_symlink() {
        EntryKind::Symlink
    } else {
        EntryKind::Other
    }
}

impl DirHandle for CapDir {
    fn open_root(path: &Path) -> io::Result<Self> {
        let dir = Dir::open_ambient_dir(path, cap_std::ambient_authority())?;
        Ok(CapDir { dir })
    }

    fn open_subdir(&self, name: &OsStr) -> io::Result<Self> {
        // Open with terminal no-follow, then check the type on the handle
        // before rewrapping it as a Dir (C4).
        let file = self.dir.open_with(
            Path::new(name),
            nofollow_options()
                .read(true)
                .custom_flags(OFlags::NONBLOCK.bits() as i32),
        )?;
        let md = file.metadata()?;
        if !md.is_dir() {
            return Err(Errno::NOTDIR.into());
        }
        Ok(CapDir {
            dir: Dir::from_std_file(file.into_std()),
        })
    }

    fn open_file(&self, name: &OsStr) -> io::Result<File> {
        Ok(self
            .dir
            .open_with(
                Path::new(name),
                nofollow_options()
                    .read(true)
                    .custom_flags(OFlags::NONBLOCK.bits() as i32),
            )?
            .into_std())
    }

    fn open_file_write(&self, name: &OsStr) -> io::Result<File> {
        Ok(self
            .dir
            .open_with(Path::new(name), nofollow_options().read(true).write(true))?
            .into_std())
    }

    fn open_file_read_append(&self, name: &OsStr) -> io::Result<File> {
        Ok(self
            .dir
            .open_with(
                Path::new(name),
                nofollow_options()
                    .read(true)
                    .append(true)
                    .custom_flags(OFlags::NONBLOCK.bits() as i32),
            )?
            .into_std())
    }

    fn symlink_metadata(&self, name: &OsStr) -> io::Result<EntryMeta> {
        let md = self.dir.symlink_metadata(Path::new(name))?;
        // The comparison backend leaves the capture additions (`mode`,
        // `special`) at their unobservable `None` — cap-std's metadata
        // surface does not expose the POSIX vocabulary without backend
        // work; the capture lane runs on the std backend.
        Ok(EntryMeta {
            kind: kind_of(md.file_type()),
            len: md.len(),
            mode: None,
            special: None,
            facts: None,
        })
    }

    fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
        self.dir.read_link(Path::new(name))
    }

    fn entries(&self) -> io::Result<Vec<DirEntryInfo>> {
        let mut out = Vec::new();
        for entry in self.dir.entries()? {
            let entry = entry?;
            let kind = match entry.file_type() {
                Ok(ft) => kind_of(ft),
                Err(_) => EntryKind::Unknown,
            };
            out.push(DirEntryInfo {
                name: entry.file_name(),
                kind,
            });
        }
        Ok(out)
    }

    fn create_dir(&self, name: &OsStr) -> io::Result<()> {
        self.dir.create_dir(Path::new(name))
    }

    fn create_staging(&self, name: &OsStr) -> io::Result<File> {
        Ok(self
            .dir
            .open_with(
                Path::new(name),
                nofollow_options().write(true).create_new(true),
            )?
            .into_std())
    }

    fn create_file_append(&self, name: &OsStr) -> io::Result<File> {
        Ok(self
            .dir
            .open_with(
                Path::new(name),
                nofollow_options().write(true).append(true).create_new(true),
            )?
            .into_std())
    }

    fn rename(&self, from: &OsStr, dest_dir: &Self, to: &OsStr) -> io::Result<()> {
        self.dir
            .rename(Path::new(from), &dest_dir.dir, Path::new(to))
    }

    fn rename_noreplace(&self, from: &OsStr, dest_dir: &Self, to: &OsStr) -> io::Result<()> {
        use std::os::fd::AsFd;
        retry_on_intr(|| {
            rustix::fs::renameat_with(
                self.dir.as_fd(),
                from,
                dest_dir.dir.as_fd(),
                to,
                rustix::fs::RenameFlags::NOREPLACE,
            )
        })
        .map_err(io::Error::from)
    }

    fn replace_verified(
        &self,
        from: &OsStr,
        dest_dir: &Self,
        to: &OsStr,
        expected_id: crate::backend::FileId,
        source_id: crate::backend::FileId,
    ) -> io::Result<crate::backend::ReplaceVerified> {
        use std::os::fd::AsFd;
        crate::backend::unix_replace_verified(
            self,
            from,
            dest_dir,
            to,
            expected_id,
            source_id,
            |a, f, b, t| {
                retry_on_intr(|| {
                    rustix::fs::renameat_with(
                        a.dir.as_fd(),
                        f,
                        b.dir.as_fd(),
                        t,
                        rustix::fs::RenameFlags::EXCHANGE,
                    )
                })
                .map_err(io::Error::from)
            },
        )
    }

    fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        self.dir.remove_file(Path::new(name))
    }

    fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
        // cap-std `Dir::remove_dir` is rmdir(2): refuses non-empty trees.
        self.dir.remove_dir(Path::new(name))
    }

    fn create_symlink(&self, target: &OsStr, name: &OsStr) -> io::Result<()> {
        // NOT `Dir::symlink`: cap-std containment-checks the TARGET of a
        // symlink it creates, which conflicts with the A5 law this crate
        // enforces (link targets may point anywhere; only traversal is
        // contained). Create through the pinned descriptor's procfs path
        // instead — symlink(2) never resolves `target`, and an existing
        // entry at `name` fails EEXIST.
        use std::os::fd::{AsFd, AsRawFd};
        let fd = self.dir.as_fd().as_raw_fd();
        let mut link: std::ffi::OsString = format!("/proc/self/fd/{fd}/").into();
        link.push(name);
        std::os::unix::fs::symlink(target, link)
    }

    fn chmod(&self, name: &OsStr, mode: u32) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        // Same discipline as std_impl: no-follow open, fchmod the handle.
        let file = self.dir.open_with(
            Path::new(name),
            nofollow_options()
                .read(true)
                .custom_flags(OFlags::NONBLOCK.bits() as i32),
        )?;
        // fchmod the opened handle (into_std keeps the same descriptor).
        file.into_std()
            .set_permissions(std::fs::Permissions::from_mode(mode))
    }

    fn sync_dir(&self) -> io::Result<bool> {
        // cap-std Dir handles can be O_PATH, which fsync rejects with EBADF.
        // Reopen the pinned directory through /proc/self/fd with read access
        // so the sync always uses an fsyncable descriptor.
        use std::os::fd::{AsFd, AsRawFd};
        use std::os::unix::fs::OpenOptionsExt as _;
        let fd = self.dir.as_fd().as_raw_fd();
        let readable = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(OFlags::DIRECTORY.bits() as i32)
            .open(format!("/proc/self/fd/{fd}"))?;
        crate::barriers::directory();
        readable.sync_all()?;
        Ok(true)
    }

    fn identity(&self) -> io::Result<HandleIdentity> {
        let md = self.dir.dir_metadata()?;
        Ok(HandleIdentity {
            device: md.dev(),
            inode: u128::from(md.ino()),
        })
    }
}
