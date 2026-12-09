//! A pinned directory's current path, read from its handle
//! (`GetFinalPathNameByHandleW`). Part of the Windows backend, under its
//! scoped `allow(unsafe_code)`.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::mem::zeroed;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;

use windows_sys::Win32::Foundation::HANDLE;
pub(super) use windows_sys::Win32::Storage::FileSystem::VOLUME_NAME_GUID;
use windows_sys::Win32::Storage::FileSystem::{
    GetFileInformationByHandle, GetFinalPathNameByHandleW, BY_HANDLE_FILE_INFORMATION,
};

/// The CURRENT absolute path of the pinned directory, derived from the
/// handle at call time (never a cached string), for the two operations
/// with no handle-relative public API (I1). Flags 0 =
/// FILE_NAME_NORMALIZED | VOLUME_NAME_DOS → `\\?\C:\...`.
pub(super) fn handle_path(file: &File) -> io::Result<PathBuf> {
    handle_path_as(file, 0)
}

/// [`handle_path`] with explicit `GetFinalPathNameByHandleW` flags;
/// `VOLUME_NAME_GUID` names the volume as `\\?\Volume{guid}\`, which every
/// mounted volume has (one without a drive letter has no DOS name).
pub(super) fn handle_path_as(file: &File, flags: u32) -> io::Result<PathBuf> {
    let mut buf = vec![0u16; 512];
    loop {
        // Safety: `buf` is a live, correctly sized wide buffer; the return
        // is the written/required length per the API contract.
        let n = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle() as HANDLE,
                buf.as_mut_ptr(),
                buf.len() as u32,
                flags,
            )
        };
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        if (n as usize) < buf.len() {
            return Ok(PathBuf::from(OsString::from_wide(&buf[..n as usize])));
        }
        buf.resize(n as usize + 1, 0);
    }
}

/// Hard-link count of one live Windows handle (`BY_HANDLE_FILE_INFORMATION.nNumberOfLinks`).
pub(crate) fn file_link_count(file: &File) -> io::Result<u64> {
    // Safety: `info` is a POD out-param of the expected size and `file` owns a
    // valid handle for the duration of the call.
    unsafe {
        let mut info: BY_HANDLE_FILE_INFORMATION = zeroed();
        if GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info.nNumberOfLinks as u64)
    }
}
