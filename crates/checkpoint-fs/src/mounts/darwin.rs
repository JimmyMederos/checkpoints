//! A bounded census for Darwin's read-only mount reporting.

use std::collections::HashMap;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Mounted filesystems as seen by one kernel census.
pub struct DarwinMounts(HashMap<PathBuf, (libc::fsid_t, Vec<u8>)>);

impl DarwinMounts {
    /// Read kernel-cached mount data without opening any mount point.
    pub fn snapshot() -> io::Result<Self> {
        const MAX_MOUNTS: usize = 4096;
        let mut rows = Vec::<libc::statfs>::with_capacity(MAX_MOUNTS);
        let capacity_bytes = (MAX_MOUNTS * std::mem::size_of::<libc::statfs>()) as libc::c_int;
        // SAFETY: rows owns a suitably aligned allocation with at least
        // capacity_bytes writable bytes. getfsstat initializes the returned
        // number of complete statfs rows. Only those rows become visible.
        #[allow(unsafe_code)]
        let rows = unsafe {
            let count = libc::getfsstat(rows.as_mut_ptr(), capacity_bytes, libc::MNT_NOWAIT);
            if count < 0 {
                return Err(io::Error::last_os_error());
            }
            let count = count as usize;
            if count >= MAX_MOUNTS {
                return Err(io::Error::other("Darwin mount census filled its buffer"));
            }
            rows.set_len(count);
            rows
        };
        let mut mounts = HashMap::with_capacity(rows.len());
        for row in rows {
            let name = field_bytes(&row.f_mntonname);
            let path = Path::new(std::ffi::OsStr::from_bytes(&name));
            if !path.is_absolute() {
                return Err(io::Error::other(
                    "Darwin mount census returned a non-absolute path",
                ));
            }
            let identity = (row.f_fsid, field_bytes(&row.f_mntfromname));
            if mounts.insert(path.to_owned(), identity).is_some() {
                return Err(io::Error::other(
                    "Darwin mount census returned an ambiguous mount path",
                ));
            }
        }
        Ok(Self(mounts))
    }

    /// Both censuses name the same mounted filesystem at `path`.
    pub fn same_mount_at(&self, later: &Self, path: &Path) -> bool {
        self.0
            .get(path)
            .is_some_and(|mount| later.0.get(path) == Some(mount))
    }
}

fn field_bytes(field: &[libc::c_char]) -> Vec<u8> {
    field
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect()
}
