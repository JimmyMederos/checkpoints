//! Handle-pinned conditional replacement for the Windows backend.
//!
//! Windows NTFS has no single-call `RENAME_EXCHANGE`. To replace `(dest_dir, to)`
//! with `(source, from)` ONLY while `(dest_dir, to)` holds `expected_id`, we:
//!
//! 1. Open `(dest_dir, to)` no-follow, non-directory, with
//!    `DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE` and share mode
//!    `FILE_SHARE_READ | FILE_SHARE_WRITE` (omitting `FILE_SHARE_DELETE` so no
//!    other process can rename, replace, or delete `(dest_dir, to)` underneath
//!    us).
//! 2. Verify `file_id(&target) == expected_id`. Any absence, reparse point,
//!    directory, or ID mismatch returns without mutating the filesystem.
//! 3. Rename `target` BY HANDLE (`FileRenameInformationEx` / `FileRenameInformation`,
//!    `replace = false`) into `source` under a fresh non-colliding `marker-*` name.
//! 4. Immediately place `(source, from)` at `(dest_dir, to)` with
//!    `rename_noreplace` so any concurrent newcomer that fills the brief vacancy
//!    is never overwritten.
//! 5. Mark the displaced `target` handle deleted by handle (`mark_deleted`) once
//!    `(source, from)` takes the name (never truncating its inode).

use std::ffi::OsStr;
use std::fs::File;
use std::io;

use super::{
    check_component, mark_deleted, nt_err, nt_open, nt_open_shared, rename_handle, Reparse, WinDir,
    ERROR_CANT_RESOLVE_FILENAME, ERROR_DIRECTORY, STATUS_FILE_IS_A_DIRECTORY,
};
use crate::backend::{DirHandle, FileId, ReplaceVerified};
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_SYNCHRONOUS_IO_NONALERT,
};
use windows_sys::Win32::Foundation::NTSTATUS;
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, SYNCHRONIZE,
};

pub(super) fn rename_err(status: NTSTATUS) -> io::Error {
    if status as u32 == STATUS_FILE_IS_A_DIRECTORY {
        return io::Error::from_raw_os_error(5);
    }
    nt_err(status)
}

pub(super) fn rename_impl(
    source: &WinDir,
    from: &OsStr,
    dest_dir: &WinDir,
    to: &OsStr,
    replace: bool,
) -> io::Result<()> {
    check_component(to)?;
    let file = nt_open(
        source.raw(),
        from,
        DELETE | SYNCHRONIZE,
        FILE_OPEN,
        FILE_SYNCHRONOUS_IO_NONALERT,
    )?;
    rename_handle(&file, dest_dir, to, replace)
}

pub(super) fn replace_verified(
    source: &WinDir,
    from: &OsStr,
    dest_dir: &WinDir,
    to: &OsStr,
    expected_id: FileId,
) -> io::Result<ReplaceVerified> {
    check_component(from)?;
    check_component(to)?;
    let target = match nt_open_shared(
        dest_dir.raw(),
        to,
        DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
        FILE_OPEN,
        FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
        Reparse::NoFollow,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
    ) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(ReplaceVerified::TargetAbsent);
        }
        Err(e) if is_identity_mismatch_open(&e) => {
            return Ok(ReplaceVerified::IdentityChanged);
        }
        Err(e) => return Err(e),
    };
    if crate::backend::file_id(&target)? != expected_id {
        return Ok(ReplaceVerified::IdentityChanged);
    }
    move_aside_by_handle(&target, source)?;
    match source.rename_noreplace(from, dest_dir, to) {
        Ok(()) => {
            let _ = mark_deleted(&target);
            drop(target);
            Ok(ReplaceVerified::Replaced)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            // A concurrent writer placed a new entry at `(dest_dir, to)` during
            // the brief vacancy. Leave the newcomer intact. If `source` is a
            // separate staging directory (pack replacement), clean up the
            // displaced duplicate; if `source == dest_dir` (removal finish),
            // leave the displaced file unharmed so nothing is lost on refusal.
            let same_dir = source
                .identity()
                .ok()
                .zip(dest_dir.identity().ok())
                .is_some_and(|(a, b)| a == b);
            if !same_dir {
                let _ = mark_deleted(&target);
            }
            drop(target);
            Ok(ReplaceVerified::IdentityChanged)
        }
        Err(e) => {
            let _ = rename_handle(&target, dest_dir, to, false);
            Err(e)
        }
    }
}

fn is_identity_mismatch_open(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(ERROR_CANT_RESOLVE_FILENAME | ERROR_DIRECTORY)
    ) || e.kind() == io::ErrorKind::IsADirectory
}

fn move_aside_by_handle(target: &File, aside_dir: &WinDir) -> io::Result<()> {
    for _ in 0..16 {
        let candidate =
            crate::rooted::staging_name("marker").map_err(|err| io::Error::other(err.message))?;
        match rename_handle(target, aside_dir, OsStr::new(&candidate), false) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists))
}
