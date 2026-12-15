//! The one open by name, relative to a held handle. Part of the Windows
//! backend, under its scoped `allow(unsafe_code)`.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::mem::zeroed;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;
use std::ptr;

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    NtCreateFile, FILE_COMPLETE_IF_OPLOCKED, FILE_CREATE, FILE_DELETE_ON_CLOSE, FILE_OPEN,
    FILE_OPEN_REPARSE_POINT,
};
use windows_sys::Win32::Foundation::{
    ERROR_FILENAME_EXCED_RANGE, HANDLE, STATUS_OPLOCK_BREAK_IN_PROGRESS, UNICODE_STRING,
};
use windows_sys::Win32::Security::PSECURITY_DESCRIPTOR;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ACCESS_RIGHTS, FILE_ATTRIBUTE_NORMAL, FILE_READ_ATTRIBUTES, FILE_SHARE_MODE,
    FILE_WRITE_ATTRIBUTES, SYNCHRONIZE,
};
use windows_sys::Win32::System::Kernel::{OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use super::{nt_err, wait_limit, Reparse};

/// [`nt_open_unchecked`] that gives a created entry the security descriptor
/// `descriptor` (null: inherited from the parent). Private directories only.
#[allow(clippy::too_many_arguments)]
pub(super) fn nt_open_unchecked_with(
    root: HANDLE,
    name: &OsStr,
    access: FILE_ACCESS_RIGHTS,
    disposition: u32,
    options: u32,
    reparse: Reparse,
    share: FILE_SHARE_MODE,
    descriptor: PSECURITY_DESCRIPTOR,
) -> io::Result<File> {
    // An open waits for nobody's answer but a lease's, and one that is cut
    // short has done nothing: not so if it replaced the file or deleted it
    // when the handle closes. No caller asks for either.
    debug_assert!(matches!(disposition, FILE_OPEN | FILE_CREATE));
    debug_assert_eq!(options & FILE_DELETE_ON_CLOSE, 0);
    // Counted UTF-16 WITHOUT trailing NUL: UNICODE_STRING is length-bound.
    let name_wide: Vec<u16> = name.encode_wide().collect();
    // `Length` is a u16 count of BYTES: a longer name would wrap, and the
    // kernel would be asked for a prefix of it (a different file).
    let byte_len = u16::try_from(name_wide.len() * 2)
        .map_err(|_| io::Error::from_raw_os_error(ERROR_FILENAME_EXCED_RANGE as i32))?;
    let mut object_name = UNICODE_STRING {
        Length: byte_len,
        MaximumLength: byte_len,
        Buffer: name_wide.as_ptr() as *mut u16,
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: root,
        ObjectName: &mut object_name,
        Attributes: match reparse {
            Reparse::NoFollow => (OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE) as u32,
            Reparse::OpenTheLink => OBJ_CASE_INSENSITIVE as u32,
        },
        SecurityDescriptor: descriptor.cast_const(),
        SecurityQualityOfService: ptr::null(),
    };
    let options = match reparse {
        Reparse::NoFollow => options,
        Reparse::OpenTheLink => options | FILE_OPEN_REPARSE_POINT,
    };
    let open = |options: u32| {
        // Safety: every pointer references live stack/heap storage for the
        // duration of the call; `iosb` and `handle` are out-params written by
        // the callee; sizes follow the NT API contract.
        let mut iosb: IO_STATUS_BLOCK = unsafe { zeroed() };
        let mut handle: HANDLE = ptr::null_mut();
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                access,
                &attributes,
                &mut iosb,
                ptr::null(), // no allocation size
                FILE_ATTRIBUTE_NORMAL,
                share, // full sharing, like other tools do, unless the caller needs writers kept out
                disposition,
                options,
                ptr::null(),
                0,
            )
        };
        if status < 0 {
            return Err(nt_err(status));
        }
        // Safety: success means `handle` is a valid open handle whose
        // ownership transfers to the File.
        let file = unsafe { File::from_raw_handle(handle) };
        if status == STATUS_OPLOCK_BREAK_IN_PROGRESS {
            // Only with FILE_COMPLETE_IF_OPLOCKED: another program has not let
            // go of the file yet. The plain open would still wait for it, so
            // this is not the open that was asked for
            // (ERROR_OPLOCK_BREAK_IN_PROGRESS).
            return Err(nt_err(status));
        }
        Ok(file)
    };
    // An open for anything but attributes breaks another program's oplock,
    // and waits for that program (measured; reading the owner, READ_CONTROL,
    // is such an open too: a batch lease makes it wait): see
    // `wait_limit::open`. A caller that asks not to wait has its answer as it
    // comes.
    const WAITS_FOR_NOBODY: FILE_ACCESS_RIGHTS =
        FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | SYNCHRONIZE;
    if access & !WAITS_FOR_NOBODY == 0 || options & FILE_COMPLETE_IF_OPLOCKED != 0 {
        return open(options);
    }
    wait_limit::open(|if_oplocked| match if_oplocked {
        true => open(options | FILE_COMPLETE_IF_OPLOCKED),
        false => open(options),
    })
}
