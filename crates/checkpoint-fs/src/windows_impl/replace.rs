//! Handle-pinned conditional replacement and in-place durability sync for the
//! Windows backend.
//!
//! ## Conditional same-directory removal-marker replacement (`replace_verified`)
//!
//! Windows NTFS has no single-call `RENAME_EXCHANGE`. To replace `(dest_dir, to)`
//! with `(source, from)` in the same directory ONLY while `(dest_dir, to)` holds
//! `expected_id`, we:
//!
//! 1. Open `(dest_dir, to)` no-follow, non-directory, with
//!    `DELETE | FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | SYNCHRONIZE`
//!    (falling back to `DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE` on
//!    `PermissionDenied`) and share mode `FILE_SHARE_READ | FILE_SHARE_WRITE`
//!    (omitting `FILE_SHARE_DELETE` so no other process can rename, replace, or
//!    delete `(dest_dir, to)` underneath us).
//! 2. Verify `file_id(&target) == expected_id`. Any absence, reparse point,
//!    directory, or ID mismatch returns without mutating the filesystem.
//! 3. Rename `target` BY HANDLE (`FileRenameInformationEx` / `FileRenameInformation`,
//!    `replace = false`) **within `dest_dir`** under an attributable marker name
//!    `marker.<to>.<pid>-<16hex>.tmp`, so a crash before step 4 attributes the
//!    displaced object directly to `<to>` and restores it.
//! 4. Immediately place `(source, from)` at `(dest_dir, to)` with
//!    `rename_noreplace` so any concurrent newcomer that fills the brief vacancy
//!    is never overwritten.
//! 5. Once `(source, from)` holds `(dest_dir, to)`, unlink `target` by handle
//!    with `mark_deleted(&target, true)` (`FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE`
//!    with legacy fallback clearing read-only on `target`, propagating any error).
//!    On `AlreadyExists`, leave BOTH the newcomer and the displaced verified file
//!    intact.
//!
//! ## Verified in-place flush (`sync_file_verified`)
//!
//! `FlushFileBuffers` requires write access on Windows. When an existing
//! verified file is read-only (`FILE_ATTRIBUTE_READONLY`), we open it by handle
//! with `FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES`, verify `expected_id`,
//! clear `FILE_ATTRIBUTE_READONLY` on THAT handle (armed with an RAII restore
//! guard), open a verified write handle and call `sync_all()`, then restore
//! `FILE_ATTRIBUTE_READONLY` on the original handle before returning. The file
//! never leaves its canonical name.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::windows::fs::MetadataExt;

use super::{
    check_component, extended_unsupported, forced_win32_error, mark_deleted, nt_err, nt_open,
    nt_open_reparse, nt_open_shared, set_readonly_on_handle, Reparse, WinDir,
    ERROR_CANT_RESOLVE_FILENAME, ERROR_DIRECTORY, SHARE_ALL, STATUS_FILE_IS_A_DIRECTORY,
};
use crate::backend::{file_id, DirHandle, FileId, ReplaceVerified, SharingConflict, SyncVerified};
use crate::wait_limit::with_reserve;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::ptr;
use windows_sys::Wdk::Storage::FileSystem::{
    FileRenameInformation, FileRenameInformationEx, NtSetInformationFile, FILE_INFORMATION_CLASS,
    FILE_RENAME_INFORMATION, FILE_RENAME_POSIX_SEMANTICS, FILE_RENAME_REPLACE_IF_EXISTS,
};
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_SYNCHRONOUS_IO_NONALERT,
};
use windows_sys::Win32::Foundation::NTSTATUS;
use windows_sys::Win32::Foundation::{ERROR_FILENAME_EXCED_RANGE, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_READONLY, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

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
    if replace {
        // The name to be replaced is never opened by the rename itself: a
        // bind link there would take the replacement in its backing
        // directory (I5). Look at it first. Only an entry that passed the
        // look, or no entry at all, may be replaced: any other error (a
        // crossing, or a name that refuses even FILE_READ_ATTRIBUTES) means
        // nobody looked, and the rename does not go ahead.
        match nt_open_reparse(
            dest_dir.raw(),
            to,
            FILE_READ_ATTRIBUTES,
            FILE_OPEN,
            0,
            Reparse::OpenTheLink,
        ) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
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
    // The full ids (the volume's 64-bit serial, the 128-bit file id).
    if source.file_id()? != dest_dir.file_id()? {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Windows replace_verified only supports same-directory removal marker swaps",
        ));
    }
    let open_target = |access: u32| {
        nt_open_shared(
            dest_dir.raw(),
            to,
            access,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
            Reparse::NoFollow,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
        )
    };
    let target =
        match open_target(DELETE | FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | SYNCHRONIZE) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                match open_target(DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE) {
                    Ok(file) => file,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        return Ok(ReplaceVerified::TargetAbsent);
                    }
                    Err(e) if is_identity_mismatch_open(&e) => {
                        return Ok(ReplaceVerified::IdentityChanged);
                    }
                    Err(e) => return Err(e),
                }
            }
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
    let to_str = to.to_str().unwrap_or("");
    move_aside_by_handle(&target, dest_dir, to_str)?;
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
            // attributable marker name).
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
            let _ = with_reserve(|| rename_handle(&target, dest_dir, to, false));
            Err(e)
        }
    }
}

pub(super) fn sync_file_verified(
    dir: &WinDir,
    name: &OsStr,
    expected_id: FileId,
) -> io::Result<SyncVerified> {
    check_component(name)?;
    // Fast path: directly open a verified write handle and call FlushFileBuffers.
    match dir.open_file_write(name) {
        Ok(writable) => {
            if file_id(&writable)? != expected_id {
                return Ok(SyncVerified::IdentityChanged);
            }
            crate::barriers::file();
            writable.sync_all()?;
            return Ok(SyncVerified::Synced);
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound || is_identity_mismatch_open(&e) => {
            return Ok(SyncVerified::IdentityChanged);
        }
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {}
        Err(e) => return Err(e),
    }

    // Slow path (read-only file): open by handle with attribute access, verify
    // `expected_id`, temporarily clear FILE_ATTRIBUTE_READONLY on THIS handle,
    // flush through a verified write handle, and restore FILE_ATTRIBUTE_READONLY
    // on THIS handle via RAII guard before returning.
    let attr_handle = match nt_open_shared(
        dir.raw(),
        name,
        FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | SYNCHRONIZE,
        FILE_OPEN,
        FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
        Reparse::NoFollow,
        SHARE_ALL,
    ) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound || is_identity_mismatch_open(&e) => {
            return Ok(SyncVerified::IdentityChanged);
        }
        Err(e) => return Err(e),
    };
    if file_id(&attr_handle)? != expected_id {
        return Ok(SyncVerified::IdentityChanged);
    }
    let was_readonly = attr_handle.metadata()?.file_attributes() & FILE_ATTRIBUTE_READONLY != 0;
    if !was_readonly {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
    }

    struct RestoreReadonly<'a> {
        file: &'a File,
        armed: bool,
    }
    impl Drop for RestoreReadonly<'_> {
        fn drop(&mut self) {
            if self.armed {
                let _ = set_readonly_on_handle(self.file, true);
            }
        }
    }

    // Armed BEFORE the clear: `set_readonly_on_handle` can clear the bit and
    // still fail afterwards (its read-back `metadata()`), and the file must
    // not be left writable then. Restoring is idempotent (a file that is
    // still read-only is left as it is), so the guard stays armed even when
    // the clear reports failure.
    let mut guard = RestoreReadonly {
        file: &attr_handle,
        armed: true,
    };
    set_readonly_on_handle(&attr_handle, false)?;

    let flush_res: io::Result<SyncVerified> = (|| {
        let writable = match dir.open_file_write(name) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound || is_identity_mismatch_open(&e) => {
                return Ok(SyncVerified::IdentityChanged);
            }
            Err(e) => return Err(e),
        };
        if file_id(&writable)? != expected_id {
            return Ok(SyncVerified::IdentityChanged);
        }
        crate::barriers::file();
        writable.sync_all()?;
        Ok(SyncVerified::Synced)
    })();

    guard.armed = false;
    let restore_res = set_readonly_on_handle(&attr_handle, true);
    match (flush_res, restore_res) {
        (Ok(verdict), Ok(())) => Ok(verdict),
        (Err(flush_err), _) => Err(flush_err),
        (Ok(_), Err(restore_err)) => Err(restore_err),
    }
}

fn is_identity_mismatch_open(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(ERROR_CANT_RESOLVE_FILENAME | ERROR_DIRECTORY)
    ) || e.kind() == io::ErrorKind::IsADirectory
}

fn move_aside_by_handle(target: &File, dest_dir: &WinDir, to_name: &str) -> io::Result<()> {
    for _ in 0..16 {
        let candidate = crate::rooted::removal_marker_name(to_name)
            .map_err(|err| io::Error::other(err.message))?;
        match rename_handle(target, dest_dir, OsStr::new(&candidate), false) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::from(io::ErrorKind::AlreadyExists))
}

pub(super) fn sharing_conflict(dir: &WinDir, name: &OsStr) -> io::Result<SharingConflict> {
    let sharing_violation = |opened: io::Result<File>| match opened {
        Ok(_) => Ok(false),
        Err(e) if e.raw_os_error() == Some(32) => Ok(true),
        Err(e) => Err(e),
    };
    let writer = sharing_violation(nt_open_shared(
        dir.raw(),
        name,
        FILE_READ_DATA | SYNCHRONIZE,
        FILE_OPEN,
        FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
        Reparse::NoFollow,
        FILE_SHARE_READ | FILE_SHARE_DELETE,
    ))?;
    let no_delete = sharing_violation(nt_open_shared(
        dir.raw(),
        name,
        DELETE | SYNCHRONIZE,
        FILE_OPEN,
        FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
        Reparse::NoFollow,
        SHARE_ALL,
    ))?;
    Ok(match (writer, no_delete) {
        (true, true) => SharingConflict::Both,
        (true, false) => SharingConflict::Writer,
        (false, true) => SharingConflict::NoDelete,
        (false, false) => SharingConflict::Unknown,
    })
}

/// Rename the entry `from` of `source` to the single component `to` of
/// `dest_dir`, RELATIVE TO THE HELD DESTINATION HANDLE (I1): the new name is
/// `to` and `FILE_RENAME_INFORMATION.RootDirectory` is `dest_dir`'s handle, set
/// through `NtSetInformationFile` (the Win32 `SetFileInformationByHandle`
/// refuses a non-null `RootDirectory`, which is why the destination used to be
/// derived from `GetFinalPathNameByHandle` and could follow a swapped
/// ancestor). Nothing here resolves a path: both ends are handles.
///
/// Replacing uses POSIX semantics (`FILE_RENAME_POSIX_SEMANTICS`, Windows 10
/// 1809 on NTFS), as the unlink does (W3): the new file takes the name at once
/// and a program holding the old one open with `FILE_SHARE_DELETE` keeps
/// reading its bytes, where the legacy replace failed `EACCES` for any open
/// handle. A holder WITHOUT `FILE_SHARE_DELETE`, and the read-only attribute,
/// still refuse (a sharing violation / access denied): nothing is replaced.
/// Only "this volume or OS does not know the extended rename" (the codes of
/// [`extended_unsupported`]) falls back to the legacy rename, with the legacy
/// semantics; every other error is returned.
pub(super) fn rename_handle(
    file: &File,
    dest_dir: &WinDir,
    to: &OsStr,
    replace: bool,
) -> io::Result<()> {
    // The destination is a single plain name; the kernel treats a relative
    // `FileName` with separators as a path below `RootDirectory`.
    check_component(to)?;
    let name_wide: Vec<u16> = to.encode_wide().collect();
    let name_bytes = name_wide.len() * 2;
    // The kernel keeps the name in a counted string whose length is a u16:
    // a longer one is cut short, and the rename lands on a prefix of it, which
    // can be an existing file (measured: a 32769-unit name replaced `a`).
    if u16::try_from(name_bytes).is_err() {
        return Err(io::Error::from_raw_os_error(
            ERROR_FILENAME_EXCED_RANGE as i32,
        ));
    }
    let name_at = std::mem::offset_of!(FILE_RENAME_INFORMATION, FileName);
    // The kernel refuses a request shorter than the whole struct (24 bytes,
    // trailing padding included) with STATUS_INFO_LENGTH_MISMATCH, and the
    // struct already holds room for one UTF-16 unit: a one-character name makes
    // `name_at + name_bytes` only 22. Never ask for less than the struct.
    let size = (name_at + name_bytes).max(size_of::<FILE_RENAME_INFORMATION>());
    // u64-allocated so the HANDLE member is aligned.
    let mut buf = vec![0u64; size.div_ceil(8)];
    let extended_flags = if replace {
        FILE_RENAME_REPLACE_IF_EXISTS | FILE_RENAME_POSIX_SEMANTICS
    } else {
        0
    };
    let mut set_now = |class: FILE_INFORMATION_CLASS, flags: u32| -> NTSTATUS {
        // Safety: `buf` is aligned and holds the header plus the counted name;
        // every field is written before the call and the name copy stays
        // inside the allocation; the handles are live for the call.
        unsafe {
            let info = buf.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
            (*info).Anonymous.Flags = flags;
            (*info).RootDirectory = dest_dir.raw();
            (*info).FileNameLength = name_bytes as u32;
            ptr::copy_nonoverlapping(
                name_wide.as_ptr().cast::<u8>(),
                buf.as_mut_ptr().cast::<u8>().add(name_at),
                name_bytes,
            );
            let mut iosb: IO_STATUS_BLOCK = zeroed();
            NtSetInformationFile(
                file.as_raw_handle() as HANDLE,
                &mut iosb,
                buf.as_ptr().cast(),
                size as u32,
                class,
            )
        }
    };
    // A rename breaks the leases other programs have on the entry, on what it
    // replaces, and on anything beneath a directory, and waits for those
    // programs (measured).
    let mut set = |class, flags| {
        super::bounded(|| match set_now(class, flags) {
            status if status < 0 => Err(rename_err(status)),
            _ => Ok(()),
        })
    };
    checkpoint_format::seam::pause_point("fs:rename-prepared-before-call");
    let first: io::Result<()> = match forced_win32_error("posix-rename") {
        Some(code) => Err(io::Error::from_raw_os_error(code)),
        None => set(FileRenameInformationEx, extended_flags),
    };
    match first {
        Ok(()) => return Ok(()),
        Err(error) if !extended_unsupported(error.raw_os_error()) => return Err(error),
        Err(_) => {}
    }
    // The legacy rename: the first byte of the union is `ReplaceIfExists`.
    set(FileRenameInformation, u32::from(replace))
}
