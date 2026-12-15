//! The replace probe: may a restore delete or replace an existing file, or
//! would it stop half way? Part of the Windows backend, under its scoped
//! `allow(unsafe_code)`.

use std::ffi::OsStr;
use std::io;
use std::os::windows::io::AsRawHandle;

use windows_sys::Wdk::Storage::FileSystem::{
    FILE_NON_DIRECTORY_FILE, FILE_SYNCHRONOUS_IO_NONALERT,
};
use windows_sys::Win32::Foundation::{GENERIC_READ, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ACCESS_RIGHTS, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_READONLY,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_WRITE_DATA, SYNCHRONIZE,
};

use super::{file_information, nt_open_reparse, nt_open_shared, Reparse, WinDir, FILE_OPEN};
use crate::backend::ReplaceProbe;

pub(super) fn probe_replace(dir: &WinDir, name: &OsStr) -> io::Result<Option<ReplaceProbe>> {
    // Attributes first, through a handle that opens the entry itself (a
    // link is not followed): the read-only attribute is what makes a
    // delete or replace fail with an access error, and it is the one
    // refusal worth naming apart.
    let probe = match nt_open_reparse(
        dir.raw(),
        name,
        FILE_READ_ATTRIBUTES,
        FILE_OPEN,
        0,
        Reparse::OpenTheLink,
    ) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let info = file_information(probe.as_raw_handle() as HANDLE)?;
    drop(probe);
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        // A directory is never replaced by a restore (and an empty one is
        // removed by the husk pass, which tolerates failure).
        return Ok(Some(ReplaceProbe::Free));
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_READONLY != 0 {
        return Ok(Some(ReplaceProbe::ReadOnly));
    }
    // Then the access both a delete and a replace need, with the sharing
    // another process's handle allows: opened and closed at once, nothing
    // is marked or renamed.
    let open = |access: FILE_ACCESS_RIGHTS| {
        nt_open_reparse(
            dir.raw(),
            name,
            access | SYNCHRONIZE,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
            Reparse::OpenTheLink,
        )
    };
    // A DELETE open SUCCEEDS on a running program's image (and on a loaded
    // DLL): the refusal only comes when the name is marked or renamed, in
    // the middle of a restore. Write access is what a mapped image refuses
    // at the open (a sharing violation), so ask for that too. Both opens
    // use full sharing, so neither disturbs another process, and neither
    // writes a byte (HAZARDS W2). The write probe is deliberately
    // conservative: a holder that did not share write also answers
    // "held", where POSIX would have replaced the file under it. A deny-write
    // ACE on the file answers "denied" for the same reason, although the
    // replace itself needs only DELETE access.
    // The third open is the one the restore itself will make to look at
    // the file before it removes or replaces it (`open_file_for_removal`):
    // it denies writers for as long as it is held, so a program that has
    // the file open for writing (and shares everything else) fails it,
    // and the restore is refused HERE, before anything is changed, rather
    // than part way (HAZARDS W16, S2-2).
    let exclusive = || {
        nt_open_shared(
            dir.raw(),
            name,
            GENERIC_READ | DELETE | SYNCHRONIZE,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
            Reparse::OpenTheLink,
            FILE_SHARE_READ | FILE_SHARE_DELETE,
        )
    };
    // One open at a time: a probe handle still open would itself be the
    // writer the last open refuses.
    let verdict = open(DELETE)
        .map(drop)
        .and_then(|()| open(FILE_WRITE_DATA).map(drop))
        .and_then(|()| exclusive().map(drop));
    match verdict {
        Ok(_) => Ok(Some(ReplaceProbe::Free)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        // ERROR_SHARING_VIOLATION: another handle without FILE_SHARE_DELETE
        // or FILE_SHARE_WRITE, or a mapped image.
        Err(e) if e.raw_os_error() == Some(32) => Ok(Some(ReplaceProbe::HeldOpen)),
        // A program that never answers the system holds it all the same.
        Err(e) if crate::wait_limit::is_held_up(&e) => Ok(Some(ReplaceProbe::HeldOpen)),
        // ERROR_ACCESS_DENIED.
        Err(e) if e.raw_os_error() == Some(5) => Ok(Some(ReplaceProbe::Denied)),
        Err(e) => Err(e),
    }
}
