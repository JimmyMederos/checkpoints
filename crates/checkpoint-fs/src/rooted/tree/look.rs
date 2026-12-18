//! Looking at what a held directory's own listing names: raw names (a Unix
//! name need not be UTF-8), one level at a time, so that nothing is resolved
//! through a path. No link is followed and no mount is entered.

use std::ffi::OsStr;
use std::io;

use checkpoint_format::CheckpointError;

use crate::backend::{DirHandle, EntryMeta};
use crate::error::io as io_err;
use crate::rooted::{is_absent, no_xdev_err, open_subdir_err, RootedDir};
use crate::ByteBudget;

use super::workspace::ChildName;

impl<D: DirHandle> RootedDir<D> {
    /// lstat the child `name`. `Ok(None)` = absent.
    pub fn look_at(&self, name: &OsStr) -> Result<Option<EntryMeta>, CheckpointError> {
        let os = ChildName::Listed(name).name()?;
        let shown = name.to_string_lossy();
        #[cfg(feature = "test-dt-unknown")]
        if let Err(e) = crate::dt_unknown_test::before_metadata(&shown) {
            if is_absent(&e) {
                return Ok(None);
            }
            return Err(io_err(e, "metadata", &shown));
        }
        match self.root.symlink_metadata(os) {
            Ok(meta) => Ok(Some(meta)),
            Err(e) if is_absent(&e) => Ok(None),
            Err(e) => Err(io_err(e, "metadata", &shown)),
        }
    }

    /// Hold the child directory `name`. `Ok(None)` = absent. One that is a
    /// mount fails `fs/mount-boundary`; where the kernel cannot refuse one (no
    /// `openat2`) only one of another device is told from a folder.
    pub fn look_into(&self, name: &OsStr) -> Result<Option<RootedDir<D>>, CheckpointError> {
        let os = ChildName::Listed(name).name()?;
        let shown = name.to_string_lossy();
        let root = match self.root.open_subdir_no_xdev(os) {
            Err(e) if e.kind() == io::ErrorKind::Unsupported => self
                .root
                .open_subdir(os)
                .map_err(|e| (is_absent(&e), open_subdir_err(e, &shown))),
            other => other.map_err(|e| (is_absent(&e), no_xdev_err(e, &shown))),
        };
        let root = match root {
            Ok(root) => root,
            Err((true, _)) => return Ok(None),
            Err((false, e)) => return Err(e),
        };
        let identity = root
            .identity()
            .map_err(|e| io_err(e, "witness child root identity", &shown))?;
        if identity.device != self.identity.device {
            return Err(crate::error::mount_boundary(&shown));
        }
        self.check_identity_not_forbidden(identity, &shown)?;
        Ok(Some(RootedDir {
            root,
            identity,
            forbidden: self.forbidden.clone(),
            no_cross_mounts: self.no_cross_mounts,
            acquired_from: None,
        }))
    }

    /// The bytes of the child `name`, a regular file of at most `budget`, as
    /// [`Self::read_file_bounded`] reads one. `Ok(None)` = absent.
    pub fn look_inside(
        &self,
        name: &OsStr,
        budget: ByteBudget,
    ) -> Result<Option<Vec<u8>>, CheckpointError> {
        let os = ChildName::Listed(name).name()?;
        let mut bytes = Vec::new();
        let read = self.stream_child(&self.root, os, &name.to_string_lossy(), budget, &mut bytes);
        Ok(read?.map(|_| bytes))
    }
}

#[cfg(unix)]
impl RootedDir<crate::backend::std_impl::StdDir> {
    /// Whose this directory is (a user id) and its permission bits, asked of the
    /// handle.
    pub fn owner_and_mode(&self) -> Result<(u32, u32), CheckpointError> {
        self.root
            .owner_and_mode()
            .map_err(|e| io_err(e, "fstat", "<root>"))
    }
}

// Linux only: a name that is not UTF-8 cannot be made on APFS.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;

    use crate::{ByteBudget, EntryKind, PlatformRootedDir};

    #[test]
    fn raw_names_are_looked_at_through_the_handle() {
        let base = std::env::temp_dir().join(format!("ckpt-look-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let odd = OsStr::from_bytes(b"d\xe9");
        std::fs::create_dir_all(base.join(odd)).unwrap();
        let _guard = checkpoint_testdir::TestDir::adopt(&base);
        std::fs::write(base.join(odd).join(OsStr::from_bytes(b"f\xff")), "bytes").unwrap();
        std::os::unix::fs::symlink(odd, base.join("link")).unwrap();
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o750)).unwrap();
        let root = PlatformRootedDir::open(&base).unwrap();
        assert_eq!(root.owner_and_mode().unwrap().1, 0o750);
        assert_eq!(root.look_at(odd).unwrap().unwrap().kind, EntryKind::Dir);
        assert!(root.look_at(OsStr::new("gone")).unwrap().is_none());
        assert!(root.look_into(OsStr::new("gone")).unwrap().is_none());
        assert!(root.look_into(OsStr::new("link")).is_err(), "not followed");
        assert!(root.look_at(OsStr::new("a/b")).is_err(), "one name");
        let dir = root.look_into(odd).unwrap().unwrap();
        let budget = |bytes| ByteBudget {
            role: "a-test",
            bytes,
        };
        let file = OsStr::from_bytes(b"f\xff");
        assert_eq!(dir.look_inside(file, budget(5)).unwrap().unwrap(), b"bytes");
        assert!(dir.look_inside(file, budget(4)).is_err());
        assert!(dir
            .look_inside(OsStr::new("gone"), budget(4))
            .unwrap()
            .is_none());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
