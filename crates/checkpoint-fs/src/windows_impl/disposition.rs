//! Deleting through a handle (`FileDispositionInfoEx`, with the legacy
//! fallback) and the read-only attribute it may have to clear. Part of the
//! Windows backend, under its scoped `allow(unsafe_code)`.

use std::fs::File;
use std::io;
use std::mem::size_of;
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::AsRawHandle;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{
    FileBasicInfo, FileDispositionInfo, FileDispositionInfoEx, SetFileInformationByHandle,
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY, FILE_BASIC_INFO, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX,
};

/// Test hook: force the extended ("POSIX semantics") call of `op`
/// (`posix-unlink` or `posix-rename`) to fail with this Win32 error code, so
/// the fallback to the legacy call, and the refusal to fall back on any other
/// error, can be tested without a volume that lacks the extended call. Set
/// `CHECKPOINT_RS_FORCE_WIN32_ERROR=<op>=<code>`; it is live ONLY in builds
/// compiled with `test-seams` and `CHECKPOINT_ALLOW_TEST_HOOKS=1`, and can
/// only make a call fail, never succeed.
pub(super) fn forced_win32_error(op: &str) -> Option<i32> {
    checkpoint_format::seam::forced_win32_error(op)
}

/// The Win32 codes that mean "this volume or this Windows does not know the
/// extended (POSIX-semantics) call": ERROR_INVALID_FUNCTION (1),
/// ERROR_NOT_SUPPORTED (50), ERROR_INVALID_PARAMETER (87). Only these fall back
/// to the legacy call; a sharing violation, an access error or a non-empty
/// directory is the answer and is returned.
pub(super) fn set_readonly_on_handle(file: &File, readonly: bool) -> io::Result<()> {
    let attributes = file.metadata()?.file_attributes();
    if (attributes & FILE_ATTRIBUTE_READONLY != 0) == readonly {
        return Ok(());
    }
    let mut attributes = attributes & !(FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_NORMAL);
    if readonly {
        attributes |= FILE_ATTRIBUTE_READONLY;
    }
    let basic = FILE_BASIC_INFO {
        // Zero leaves the timestamps to the filesystem.
        CreationTime: 0,
        LastAccessTime: 0,
        LastWriteTime: 0,
        ChangeTime: 0,
        // Zero here would leave the read-only bit set.
        FileAttributes: if attributes == 0 {
            FILE_ATTRIBUTE_NORMAL
        } else {
            attributes
        },
    };
    // Safety: `basic` is a live struct of the declared size.
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as HANDLE,
            FileBasicInfo,
            &basic as *const FILE_BASIC_INFO as *const core::ffi::c_void,
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if file.metadata()?.permissions().readonly() != readonly {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "filesystem did not apply the requested read-only attribute",
        ));
    }
    Ok(())
}

pub(super) fn extended_unsupported(code: Option<i32>) -> bool {
    matches!(code, Some(1 | 50 | 87))
}

/// Unlink the file or empty directory `file` is a handle to (DELETE access).
/// Asks for POSIX semantics first (`FILE_DISPOSITION_FLAG_POSIX_SEMANTICS`)
/// plus `FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE` when `ignore_readonly`
/// is set; falls back to legacy `FileDispositionInfo` only on `extended_unsupported`
/// (clearing `FILE_ATTRIBUTE_READONLY` on the handle first when `ignore_readonly`
/// is requested).
pub(super) fn mark_deleted(file: &File, ignore_readonly: bool) -> io::Result<()> {
    let flags = FILE_DISPOSITION_FLAG_DELETE
        | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
        | if ignore_readonly {
            FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE
        } else {
            0
        };
    let extended = FILE_DISPOSITION_INFO_EX { Flags: flags };
    let first: io::Result<()> = match forced_win32_error("posix-unlink") {
        Some(code) => Err(io::Error::from_raw_os_error(code)),
        // The delete breaks a read-handle lease on the entry, and waits for
        // the program that has it (measured).
        None => super::bounded(|| {
            // Safety: `extended` is a live struct of the declared size and
            // `file` owns a valid handle for the call.
            if unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle() as HANDLE,
                    FileDispositionInfoEx,
                    &extended as *const FILE_DISPOSITION_INFO_EX as *const core::ffi::c_void,
                    size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
                )
            } != 0
            {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }),
    };
    match first {
        Ok(()) => return Ok(()),
        // ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED, ERROR_INVALID_PARAMETER:
        // the volume or the OS predates the extended disposition.
        Err(error) if !extended_unsupported(error.raw_os_error()) => return Err(error),
        Err(_) => {}
    }
    if ignore_readonly {
        let _ = set_readonly_on_handle(file, false);
    }
    let legacy = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    super::bounded(|| {
        // Safety: `legacy` is a live struct of the declared size.
        if unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle() as HANDLE,
                FileDispositionInfo,
                &legacy as *const FILE_DISPOSITION_INFO as *const core::ffi::c_void,
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })
}
