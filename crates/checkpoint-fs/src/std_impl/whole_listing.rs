use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStringExt;

use rustix::fs::{seek, RawDir, SeekFrom};
use rustix::io::{retry_on_intr, Errno};

use super::{entry_kind, DirEntryInfo, StdDir};

impl StdDir {
    /// One attempt at [`super::DirHandle::entries_whole`] with a `size`-byte
    /// buffer, reading `fd` from its start: `Ok(None)` when the listing took
    /// more than one `getdents`.
    pub(super) fn entries_in_one_call(
        fd: &impl std::os::fd::AsFd,
        size: usize,
    ) -> io::Result<Option<Vec<DirEntryInfo>>> {
        retry_on_intr(|| seek(fd, SeekFrom::Start(0)))?;
        let mut buf = vec![std::mem::MaybeUninit::<u8>::uninit(); size];
        let mut dir = RawDir::new(fd, &mut buf);
        let mut out = Vec::new();
        while let Some(entry) = dir.next() {
            let entry = match entry {
                Err(Errno::INTR) => continue,
                other => other?,
            };
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                out.push(DirEntryInfo {
                    name: OsString::from_vec(name.to_vec()),
                    kind: entry_kind(entry.file_type()),
                });
            }
            // The first call's entries are all taken: the listing is whole
            // only if the next call finds the end of the directory.
            if dir.is_buffer_empty() {
                loop {
                    match dir.next() {
                        Some(Err(Errno::INTR)) => continue,
                        Some(next) => return next.map(|_| None).map_err(io::Error::from),
                        None => return Ok(Some(out)),
                    }
                }
            }
        }
        Ok(Some(out))
    }
}
