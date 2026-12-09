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
//!    `replace = false`) **within `dest_dir`** under an attributable name that
//!    readers and recovery recognize:
//!    - when `source == dest_dir` (removal finish in `gc/<run>/removals/`):
//!      `marker.<to>.<pid>-<16hex>.tmp`, so a crash before step 4 attributes
//!      the displaced object directly to `<to>` and restores it;
//!    - when `source != dest_dir` (pack replacement in `objects/pack/`):
//!      `<stem>.replacing-<pid>-<16hex>.pack`, so the committed pack never
//!      leaves `objects/pack/`, readers keep seeing every object, and GC
//!      recovery heals it on crash.
//! 4. Immediately place `(source, from)` at `(dest_dir, to)` with
//!    `rename_noreplace` so any concurrent newcomer that fills the brief vacancy
//!    is never overwritten.
//! 5. Once `(source, from)` holds `(dest_dir, to)`, unlink `target` by handle
//!    with `mark_deleted(&target, true)` (passing
//!    `FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE` so read-only packs are
//!    cleaned up, and propagating any error instead of dropping it). On
//!    `AlreadyExists` (a concurrent newcomer filled the vacancy), leave BOTH
//!    the newcomer and the displaced verified file intact.

use std::ffi::OsStr;
use std::fs::File;
use std::io;

use super::{
    check_component, mark_deleted, nt_err, nt_open, nt_open_shared, rename_handle, Reparse, WinDir,
    ERROR_CANT_RESOLVE_FILENAME, ERROR_DIRECTORY, STATUS_FILE_IS_A_DIRECTORY,
};
use crate::backend::{file_id, DirHandle, FileId, ReplaceVerified};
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
    source_id: FileId,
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
    if file_id(&target)? != expected_id {
        return Ok(ReplaceVerified::IdentityChanged);
    }
    let same_dir = source.identity()? == dest_dir.identity()?;
    let to_str = to.to_str().unwrap_or("");
    move_aside_by_handle(&target, dest_dir, to_str, same_dir)?;
    match source.rename_noreplace(from, dest_dir, to) {
        Ok(()) => {
            let unlink_res = mark_deleted(&target, true);
            drop(target);
            unlink_res?;
            Ok(ReplaceVerified::Replaced)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            // A concurrent writer placed a new entry at `(dest_dir, to)` during
            // the brief vacancy. Never overwrite the newcomer and never delete
            // the displaced verified file (it remains in `dest_dir` under its
            // attributable recovery/replacing name).
            drop(target);
            let own_intact = source.open_file(from).ok().is_some_and(|f| {
                f.metadata().is_ok_and(|m| m.is_file()) && file_id(&f).ok() == Some(source_id)
            });
            if own_intact {
                Ok(ReplaceVerified::IdentityChanged)
            } else {
                Ok(ReplaceVerified::IdentityChangedSourceUncertain)
            }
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

fn move_aside_by_handle(
    target: &File,
    dest_dir: &WinDir,
    to_name: &str,
    same_dir: bool,
) -> io::Result<()> {
    for _ in 0..16 {
        let candidate = if same_dir {
            crate::rooted::removal_marker_name(to_name)
                .map_err(|err| io::Error::other(err.message))?
        } else {
            replacing_aside_name(to_name)?
        };
        match rename_handle(target, dest_dir, OsStr::new(&candidate), false) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists))
}

fn replacing_aside_name(to_name: &str) -> io::Result<String> {
    let raw = crate::rooted::staging_name("r").map_err(|err| io::Error::other(err.message))?;
    // `raw` is `r-<pid hex>-<16 hex>.tmp`; extract `<pid hex>-<16 hex>`.
    let core = raw
        .strip_prefix("r-")
        .and_then(|s| s.strip_suffix(".tmp"))
        .unwrap_or(&raw);
    if let Some(stem) = to_name.strip_suffix(".pack") {
        Ok(format!("{stem}.replacing-{core}.pack"))
    } else {
        Ok(format!("{to_name}.replacing-{core}.tmp"))
    }
}
