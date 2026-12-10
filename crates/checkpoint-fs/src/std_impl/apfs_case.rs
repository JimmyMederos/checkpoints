//! The case rule of an APFS volume.

use super::StdDir;
use crate::apfs::ApfsNamePolicy;
use std::os::fd::AsRawFd;

impl StdDir {
    /// The filesystem name reported for this held directory.
    pub(crate) fn filesystem_type(&self) -> std::io::Result<String> {
        let stat = rustix::io::retry_on_intr(|| rustix::fs::fstatfs(&self.file))
            .map_err(std::io::Error::from)?;
        let bytes: Vec<u8> = stat
            .f_fstypename
            .iter()
            .take_while(|&&byte| byte != 0)
            .map(|&byte| byte as u8)
            .collect();
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Ask Darwin whether this held directory's filesystem is case-sensitive
    /// (`_PC_CASE_SENSITIVE`). `1` proves sensitivity (`Some(true)`), `0`
    /// proves folding (`Some(false)`), and `-1` or any unexpected value is
    /// `None`.
    pub(crate) fn pathconf_case_sensitive(&self) -> Option<bool> {
        // U2: the macOS APFS/HFS+ case query (FS-THREAT-MODEL §6).
        // SAFETY: The fd is borrowed from the held File and live for the call.
        // Both arguments are integers and nothing is dereferenced.
        #[allow(unsafe_code)]
        let case_sensitive =
            unsafe { libc::fpathconf(self.file.as_raw_fd(), libc::_PC_CASE_SENSITIVE) };
        #[allow(clippy::unnecessary_cast)]
        let raw = case_sensitive as i64;
        super::case_probe::parse_pathconf_case_sensitive(raw)
    }

    /// The APFS comparison policy for this held directory. `fstatfs` must
    /// identify APFS or this returns `None`. Darwin's `_PC_CASE_SENSITIVE`
    /// answer on the same descriptor supplies the case rule. Only `1`
    /// proves sensitivity. A folding answer, error, or unexpected value
    /// uses the conservative folding policy.
    pub(crate) fn apfs_name_policy(&self) -> Option<ApfsNamePolicy> {
        if self.filesystem_type().ok()?.as_str() != "apfs" {
            return None;
        }
        Some(ApfsNamePolicy::new(
            self.pathconf_case_sensitive() == Some(true),
        ))
    }
}
