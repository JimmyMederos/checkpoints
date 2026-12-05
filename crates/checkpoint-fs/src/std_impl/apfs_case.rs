//! The case rule of an APFS volume.

use super::StdDir;
use crate::apfs::ApfsNamePolicy;
use std::os::fd::AsRawFd;

impl StdDir {
    /// The APFS comparison policy for this held directory. `fstatfs` must
    /// identify APFS or this returns `None`. Darwin's `_PC_CASE_SENSITIVE`
    /// answer on the same descriptor supplies the case rule. Only `1`
    /// proves sensitivity. A folding answer, error, or unexpected value
    /// uses the conservative folding policy.
    pub(crate) fn apfs_name_policy(&self) -> Option<ApfsNamePolicy> {
        let stat = rustix::fs::fstatfs(&self.file).ok()?;
        if !stat
            .f_fstypename
            .starts_with(&[b'a' as _, b'p' as _, b'f' as _, b's' as _, 0])
        {
            return None;
        }
        // U2: the macOS APFS case query (FS-THREAT-MODEL §6).
        // SAFETY: The fd is borrowed from the held File and live for the call.
        // Both arguments are integers and nothing is dereferenced.
        #[allow(unsafe_code)]
        let case_sensitive =
            unsafe { libc::fpathconf(self.file.as_raw_fd(), libc::_PC_CASE_SENSITIVE) } == 1;
        Some(ApfsNamePolicy::new(case_sensitive))
    }
}
