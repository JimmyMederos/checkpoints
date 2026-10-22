//! Windows containment backend: handle-relative opens via `NtCreateFile`
//! with `OBJ_DONT_REPARSE`, over `windows-sys`.
//!
//! THIS MODULE IS THE CRATE'S SINGLE U2 UNSAFE SITE. Per FS-THREAT-MODEL §6
//! (unsafe honesty): the crate root is `#![deny(unsafe_code)]`; the
//! `#[allow(unsafe_code)]` below is scoped to this module only, because
//! handle-relative opens on Windows genuinely cannot be expressed through
//! safe std (U2/U3 — `CreateFile2` has no root-directory parameter, so the
//! real no-follow, handle-relative primitive is the NT native API). Every
//! unsafe block here is one of: an FFI call to a documented ntdll/kernel32
//! entry point, a counted buffer fill, or a raw-handle ownership transfer.
//!
//! ## Invariants (the contract this module owes the crate)
//!
//! - I1. Every lookup resolves ONE component relative to THIS directory's
//!   handle (`OBJECT_ATTRIBUTES.RootDirectory` + counted `ObjectName`). No
//!   absolute path is re-resolved after `open_root` for walking, staging,
//!   rename, enumeration, delete, metadata, or chmod (C2/R1). A rename is
//!   `NtSetInformationFile` with `FILE_RENAME_INFORMATION.RootDirectory` set
//!   to the held destination handle and a relative name; a listing is
//!   `NtQueryDirectoryFile` on a fresh handle opened relative to the held one.
//!   (Both used to derive the directory's current path with
//!   `GetFinalPathNameByHandleW` and could be redirected by a swap between the
//!   query and the call: docs/HAZARDS.md W14.) The one documented exception is
//!   link creation (`CreateSymbolicLinkW`): it has no handle-relative form, so
//!   it derives the parent's CURRENT path from its handle at call time and
//!   appends exactly one component; the residual query-to-call window needs
//!   rename authority over the tree itself, creating a link needs a privilege
//!   Windows withholds, and the authority layer's witness/revalidate pattern
//!   (R2) is the mitigation.
//! - I2. No-follow is per-component and kernel-enforced. The win32
//!   semantics split (measured on the leg machine): `OBJ_DONT_REPARSE`
//!   REFUSES a symlink/junction/reparse point at any component — the
//!   traversal operations use it and surface
//!   `STATUS_REPARSE_POINT_ENCOUNTERED` / `STATUS_STOPPED_ON_SYMLINK`,
//!   mapped to the single DOS code [`ERROR_CANT_RESOLVE_FILENAME`] so
//!   `RootedDir` classifies them typed (C3/A5), the Windows analog of Linux
//!   ELOOP. The two operations that must ADDRESS a link rather than refuse
//!   it — `symlink_metadata` (lstat) and `remove_file` (unlink-as-a-link) —
//!   use `FILE_OPEN_REPARSE_POINT`, which opens the link itself; neither
//!   variant ever resolves the target.
//! - I3. Type checks ride the open: `FILE_DIRECTORY_FILE` /
//!   `FILE_NON_DIRECTORY_FILE` make the kernel refuse the wrong type, and
//!   the wrong-container statuses map to [`ERROR_DIRECTORY`] so
//!   `RootedDir` reports `fs/type-mismatch` (C4/P4).
//! - I4. Errors are normalized HERE: NTSTATUS never escapes this module.
//!   Names are validated by `RootedDir` before they arrive (C5), so a
//!   component reaching `nt_open` contains no separator, NUL, or `..`.
//!
//! ## What this backend deliberately does NOT do
//!
//! - `sync_dir` returns `Ok(false)`: fsync on a directory handle has no
//!   win32 equivalent, so this is a documented no-op
//!   (R5).
//! - `chmod` maps to the only mode surface win32 has: the read-only
//!   attribute, toggled by the owner-write bit through a no-follow opened
//!   handle (fchmod discipline). No modes are observed on win32, so this
//!   primitive
//!   exists for effect rehearsal and read-only toggling, not POSIX parity.
//! - `create_symlink` requires privilege or developer mode on stock
//!   Windows (`ERROR_PRIVILEGE_NOT_HELD` surfaces as a typed io error);
//!   This is a documented platform limit.
//!   Junctions and other reparse points classify as [`EntryKind::Symlink`]
//!   — the engine treats every reparse point as link-like and never
//!   follows it (A5).
//!
//! Executed by `tests/windows_leg.rs` on the Windows leg; the transcript
//! is recorded in the lane report.

// U2: the one allowed unsafe scope in the crate. See module docs.
#![allow(unsafe_code)]

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::ptr;

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FileFullDirectoryInformation, FileRenameInformation, FileRenameInformationEx, NtCreateFile,
    NtQueryDirectoryFile, NtSetInformationFile, FILE_CREATE, FILE_DIRECTORY_FILE,
    FILE_FULL_DIR_INFORMATION, FILE_INFORMATION_CLASS, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
    FILE_OPEN_REPARSE_POINT, FILE_RENAME_INFORMATION, FILE_RENAME_POSIX_SEMANTICS,
    FILE_RENAME_REPLACE_IF_EXISTS, FILE_SYNCHRONOUS_IO_NONALERT,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, GetLastError, RtlNtStatusToDosError, DUPLICATE_SAME_ACCESS,
    ERROR_CANT_RESOLVE_FILENAME as WIN_ERROR_CANT_RESOLVE_FILENAME,
    ERROR_DIRECTORY as WIN_ERROR_DIRECTORY, ERROR_FILENAME_EXCED_RANGE, ERROR_INVALID_PARAMETER,
    FILETIME, GENERIC_READ, GENERIC_WRITE, HANDLE, NTSTATUS, STATUS_REPARSE_POINT_ENCOUNTERED,
    STATUS_STOPPED_ON_SYMLINK, STILL_ACTIVE, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateSymbolicLinkW, FileBasicInfo, FileDispositionInfo, FileDispositionInfoEx, FileIdInfo,
    GetFileInformationByHandle, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
    SetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ACCESS_RIGHTS,
    FILE_ADD_FILE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
    FILE_READ_DATA, FILE_SHARE_DELETE, FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_TRAVERSE, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA,
    SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE, SYMBOLIC_LINK_FLAG_DIRECTORY, SYNCHRONIZE,
};
use windows_sys::Win32::System::Kernel::{OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use super::{
    DirEntryInfo, DirHandle, EntryKind, EntryMeta, HandleIdentity, PublicationIdentity,
    ReplaceProbe, SharingConflict,
};

/// What the OS says about a process id (the store lock's liveness probe).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessProbe {
    /// No such process (or it has exited).
    Absent,
    /// A live process, with its creation time as a decimal count of 100 ns
    /// ticks (the FILETIME) when it could be read.
    Present(Option<String>),
    /// The probe could not run (access denied, ...): callers must treat the
    /// process as possibly alive, never as dead.
    Unknown,
}

/// Probe process `pid` with `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)`,
/// `GetExitCodeProcess` and `GetProcessTimes`: no child process, no shell,
/// no locale. `ERROR_INVALID_PARAMETER` from `OpenProcess` is the documented
/// "no such pid"; every other failure is [`ProcessProbe::Unknown`].
pub fn process_probe(pid: u32) -> ProcessProbe {
    // SAFETY: plain Win32 calls on a handle this function opens and closes;
    // every out-pointer is a local, initialised, correctly sized value.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return if GetLastError() == ERROR_INVALID_PARAMETER {
                ProcessProbe::Absent
            } else {
                ProcessProbe::Unknown
            };
        }
        let mut exit: u32 = 0;
        if GetExitCodeProcess(handle, &mut exit) == 0 {
            CloseHandle(handle);
            return ProcessProbe::Unknown;
        }
        // A handle can outlive its process; an exited one is not "alive".
        if exit != STILL_ACTIVE as u32 {
            CloseHandle(handle);
            return ProcessProbe::Absent;
        }
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        let got = GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user);
        CloseHandle(handle);
        if got == 0 {
            return ProcessProbe::Present(None);
        }
        let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        ProcessProbe::Present(Some(ticks.to_string()))
    }
}

/// Strong identity of one live Windows handle for publication verification.
pub(crate) fn publication_identity(file: &File) -> io::Result<PublicationIdentity> {
    let mut info: FILE_ID_INFO = unsafe { zeroed() };
    // Safety: `info` is a correctly sized live out-param and `file` owns a
    // valid handle for the duration of the call.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as HANDLE,
            FileIdInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(PublicationIdentity {
        volume: info.VolumeSerialNumber,
        file_id: info.FileId.Identifier,
    })
}

/// The DOS code this backend reports for a no-follow refusal (a reparse
/// point met under `OBJ_DONT_REPARSE`): `ERROR_CANT_RESOLVE_FILENAME`.
/// `RootedDir` keys its typed `fs/type-mismatch` classification off this,
/// exactly as it keys off ELOOP on Linux. Re-exported for `rooted.rs`.
pub const ERROR_CANT_RESOLVE_FILENAME: i32 = WIN_ERROR_CANT_RESOLVE_FILENAME as i32;

/// The DOS code this backend reports for a wrong container type at open
/// (`STATUS_NOT_A_DIRECTORY` / `STATUS_FILE_IS_A_DIRECTORY`): the Windows
/// analog of ENOTDIR. Re-exported for `rooted.rs`.
pub const ERROR_DIRECTORY: i32 = WIN_ERROR_DIRECTORY as i32;

/// NTSTATUS `STATUS_NOT_A_DIRECTORY`.
const STATUS_NOT_A_DIRECTORY: u32 = 0xC0000103;
/// NTSTATUS `STATUS_FILE_IS_A_DIRECTORY`.
const STATUS_FILE_IS_A_DIRECTORY: u32 = 0xC00000BA;

const SHARE_ALL: FILE_SHARE_MODE = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

/// A directory handle pinned by an open Windows HANDLE (owned via `File`).
pub struct WinDir {
    file: File,
}

impl WinDir {
    fn raw(&self) -> HANDLE {
        self.file.as_raw_handle() as HANDLE
    }

    /// Enumerate THROUGH THE HELD DIRECTORY HANDLE (I1): `NtQueryDirectoryFile`
    /// on a fresh handle to this same directory, opened relative to the held
    /// one (an empty name opens the directory itself), so no path is derived
    /// and a renamed or replanted ancestor cannot redirect the listing. The
    /// fresh handle has its own cursor: concurrent listings, and the
    /// duplicated handles `RootedDir` hands out, never share one position.
    /// With `Some(limit)`, the walk stops the moment a `(limit + 1)`-th entry
    /// shows up: incremental, never a slurp.
    fn find_entries(&self, limit: Option<u64>) -> io::Result<Vec<DirEntryInfo>> {
        let cursor = nt_open_self(
            self.raw(),
            FILE_LIST_DIRECTORY | SYNCHRONIZE,
            FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
        )?;
        checkpoint_format::seam::pause_point("fs:enumerate-opened-before-read");
        // 64 KiB, 8-aligned (the entries are 8-aligned within the buffer).
        let mut buffer = vec![0u64; 8192];
        let name_at = std::mem::offset_of!(FILE_FULL_DIR_INFORMATION, FileName);
        let mut out = Vec::new();
        let mut restart: u8 = 1;
        loop {
            let mut iosb: IO_STATUS_BLOCK = unsafe { zeroed() };
            // Safety: `buffer` and `iosb` are live, correctly sized out-buffers;
            // the handle is a valid synchronous directory handle owned by `cursor`.
            let status = unsafe {
                NtQueryDirectoryFile(
                    cursor.as_raw_handle() as HANDLE,
                    ptr::null_mut(),
                    None,
                    ptr::null(),
                    &mut iosb,
                    buffer.as_mut_ptr().cast(),
                    (buffer.len() * 8) as u32,
                    FileFullDirectoryInformation,
                    0,
                    ptr::null(),
                    restart,
                )
            };
            restart = 0;
            let code = status as u32;
            if code == STATUS_NO_MORE_FILES || code == STATUS_NO_SUCH_FILE {
                return Ok(out);
            }
            if status < 0 {
                return Err(nt_err(status));
            }
            let written = iosb.Information;
            let bytes = buffer.as_ptr().cast::<u8>();
            let mut offset = 0usize;
            loop {
                // The kernel wrote `written` bytes; never read past them.
                if offset + name_at > written {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "directory listing entry runs past the returned buffer",
                    ));
                }
                // Safety: `offset + name_at <= written <= buffer size`, so
                // every field read below lies inside the written bytes. The
                // kernel aligns entries to 8 bytes, but nothing here depends
                // on it: each field is read unaligned, by value, and no
                // reference to the struct is ever formed.
                let entry = unsafe { bytes.add(offset).cast::<FILE_FULL_DIR_INFORMATION>() };
                let name_len =
                    unsafe { ptr::addr_of!((*entry).FileNameLength).read_unaligned() } as usize;
                let attributes = unsafe { ptr::addr_of!((*entry).FileAttributes).read_unaligned() };
                let next =
                    unsafe { ptr::addr_of!((*entry).NextEntryOffset).read_unaligned() } as usize;
                if offset + name_at + name_len > written || !name_len.is_multiple_of(2) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "directory listing name runs past the returned buffer",
                    ));
                }
                let mut units = vec![0u16; name_len / 2];
                // Safety: the range was bounds-checked above; `units` is a
                // separate allocation of exactly `name_len` bytes.
                unsafe {
                    ptr::copy_nonoverlapping(
                        bytes.add(offset + name_at),
                        units.as_mut_ptr().cast::<u8>(),
                        name_len,
                    );
                }
                let name = OsString::from_wide(&units);
                if name != "." && name != ".." {
                    #[cfg(test)]
                    if limit.is_some() {
                        ENTRIES_LIMITED_READ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    if let Some(limit) = limit {
                        if out.len() as u64 >= limit {
                            // The (limit + 1)-th entry: stop NOW.
                            return Err(io::Error::new(
                                io::ErrorKind::QuotaExceeded,
                                format!(
                                    "directory holds more than {limit} entries (limit crossed during enumeration)"
                                ),
                            ));
                        }
                    }
                    out.push(DirEntryInfo {
                        name,
                        kind: kind_of_attributes(attributes),
                    });
                }
                if next == 0 {
                    break;
                }
                offset += next;
            }
        }
    }
}

/// Test-only witness for the incrementality claim of
/// [`WinDir::entries_limited`]: counts entries actually consumed from the
/// FindNextFile walk, so the leg test can prove the walk STOPPED at the
/// limit instead of slurping the directory whole (the std_impl
/// `ENTRIES_LIMITED_READ` discipline).
#[cfg(test)]
pub static ENTRIES_LIMITED_READ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// UTF-16 with trailing NUL, for the Win32 path-based calls.
fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

/// Normalize an NTSTATUS to an `io::Error` carrying a DOS code (I4). The
/// reparse statuses and the wrong-container statuses are mapped by hand so
/// `RootedDir` has exactly one code to classify per condition; everything
/// else takes the canonical `RtlNtStatusToDosError` mapping, which yields
/// ERROR_FILE_NOT_FOUND / ERROR_PATH_NOT_FOUND (→ `NotFound`, the C8 absent
/// answer) for the object-name/path-not-found statuses.
fn nt_err(status: NTSTATUS) -> io::Error {
    let s = status as u32;
    let code =
        if s == STATUS_REPARSE_POINT_ENCOUNTERED as u32 || s == STATUS_STOPPED_ON_SYMLINK as u32 {
            WIN_ERROR_CANT_RESOLVE_FILENAME
        } else if s == STATUS_NOT_A_DIRECTORY || s == STATUS_FILE_IS_A_DIRECTORY {
            WIN_ERROR_DIRECTORY
        } else {
            // Safety: RtlNtStatusToDosError is a pure ntdll mapping function —
            // value in, value out, no pointers, no side effects.
            unsafe { RtlNtStatusToDosError(status) }
        };
    io::Error::from_raw_os_error(code as i32)
}

/// Defence in depth for I4: a component that reaches the kernel is ONE name.
/// A separator would make a relative open walk further, a leading
/// "backslash backslash question backslash" (or "backslash question question
/// backslash") prefix would be read as an absolute object path, `..` would
/// climb, and NUL
/// ends a name early on some paths. [`RootedDir`] already refuses all of
/// these; a backend that trusted that would be one refactor from a traversal.
/// An empty name or `.` is refused too: relative to a held handle the kernel
/// reads an empty `ObjectName` as the directory ITSELF, so `remove_dir("")`
/// would delete the held root and `rename("", ..)` would move it. The one
/// operation that needs the directory itself has its own entry point
/// ([`nt_open_self`]) and takes no name.
/// A colon is refused because NTFS reads `name:stream` as an alternate data
/// stream of `name`: `remove_file("foo::$DATA")` would delete `foo`, and
/// `create_staging("foo:new")` would make a stream on it. No name this tool
/// creates or opens holds one (a Windows file name cannot contain `:`).
fn check_component(name: &OsStr) -> io::Result<()> {
    let bad = name.is_empty()
        || name
            .encode_wide()
            .any(|unit| matches!(unit, 0 | 0x2f | 0x3a | 0x5c))
        || name == OsStr::new(".")
        || name == OsStr::new("..");
    if bad {
        // ERROR_INVALID_NAME, spelled EINVAL by `os_code`.
        return Err(io::Error::from_raw_os_error(123));
    }
    Ok(())
}

/// The heart of the backend (I1–I3): open ONE component `name` relative to
/// the directory handle `root`, no-follow (`OBJ_DONT_REPARSE` is set on
/// every call), with the type constraint carried in `options`. Returns the
/// opened handle as an owned `File`.
fn nt_open(
    root: HANDLE,
    name: &OsStr,
    access: FILE_ACCESS_RIGHTS,
    disposition: u32,
    options: u32,
) -> io::Result<File> {
    nt_open_reparse(root, name, access, disposition, options, Reparse::NoFollow)
}

/// How a single-component open treats a reparse point at the named
/// component. Note the win32 semantics split (measured on the leg machine):
/// unlike POSIX O_NOFOLLOW-then-lstat, OBJ_DONT_REPARSE REFUSES a symlinked
/// component outright, so reading the link itself (lstat) and unlinking a
/// link as a link need FILE_OPEN_REPARSE_POINT, which opens the reparse
/// point rather than its target. Both never resolve the target; they differ
/// only in whether the link may be addressed.
#[derive(PartialEq)]
enum Reparse {
    /// Refuse a reparse point (the traversal operations; C3).
    NoFollow,
    /// Open the reparse point itself (symlink_metadata, remove_file — the
    /// lstat and unlink-as-a-link operations).
    OpenTheLink,
}

fn nt_open_reparse(
    root: HANDLE,
    name: &OsStr,
    access: FILE_ACCESS_RIGHTS,
    disposition: u32,
    options: u32,
    reparse: Reparse,
) -> io::Result<File> {
    nt_open_shared(root, name, access, disposition, options, reparse, SHARE_ALL)
}

/// [`nt_open_reparse`] with a chosen share mode: what OTHER handles may do to
/// the file while this one is open.
fn nt_open_shared(
    root: HANDLE,
    name: &OsStr,
    access: FILE_ACCESS_RIGHTS,
    disposition: u32,
    options: u32,
    reparse: Reparse,
    share: FILE_SHARE_MODE,
) -> io::Result<File> {
    // `RootedDir` validated the name before it reached here (I4); this is the
    // second check, because the cost of a wrong name here is another file.
    check_component(name)?;
    nt_open_unchecked(root, name, access, disposition, options, reparse, share)
}

/// Open the directory `root` ITSELF, as a fresh handle with its own cursor
/// (an empty `ObjectName` relative to a handle names that handle's object).
/// The only caller is the listing; no entry point that takes a name from a
/// caller can reach this (see [`check_component`]).
fn nt_open_self(root: HANDLE, access: FILE_ACCESS_RIGHTS, options: u32) -> io::Result<File> {
    nt_open_unchecked(
        root,
        OsStr::new(""),
        access,
        FILE_OPEN,
        options,
        Reparse::NoFollow,
        SHARE_ALL,
    )
}

/// The open itself. Private: every caller has already vetted `name`.
fn nt_open_unchecked(
    root: HANDLE,
    name: &OsStr,
    access: FILE_ACCESS_RIGHTS,
    disposition: u32,
    options: u32,
    reparse: Reparse,
    share: FILE_SHARE_MODE,
) -> io::Result<File> {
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
        SecurityDescriptor: ptr::null(),
        SecurityQualityOfService: ptr::null(),
    };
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
            match reparse {
                Reparse::NoFollow => options,
                Reparse::OpenTheLink => options | FILE_OPEN_REPARSE_POINT,
            },
            ptr::null(),
            0,
        )
    };
    if status < 0 {
        return Err(nt_err(status));
    }
    // Safety: success means `handle` is a valid open handle whose ownership
    // transfers to the File.
    Ok(unsafe { File::from_raw_handle(handle) })
}

/// The CURRENT absolute path of the pinned directory, derived from the
/// handle at call time (never a cached string), for the two operations
/// with no handle-relative public API (I1). Flags 0 =
/// FILE_NAME_NORMALIZED | VOLUME_NAME_DOS → `\\?\C:\...`.
fn handle_path(file: &File) -> io::Result<PathBuf> {
    let mut buf = vec![0u16; 512];
    loop {
        // Safety: `buf` is a live, correctly sized wide buffer; the return
        // is the written/required length per the API contract.
        let n = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle() as HANDLE,
                buf.as_mut_ptr(),
                buf.len() as u32,
                0,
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

/// One validated component appended to the handle-derived parent path (I1).
fn child_path(dir: &WinDir, name: &OsStr) -> io::Result<OsString> {
    check_component(name)?;
    let mut p = handle_path(&dir.file)?.into_os_string();
    p.push("\\");
    p.push(name);
    Ok(p)
}

/// Is `target` (as a symlink in `dir` would resolve it) an existing
/// directory? READ-ONLY: this only picks a creation flag, it never creates,
/// opens for write, or reports where a path leads.
///
/// A bare one-component target is asked of the pinned handle itself with
/// the no-follow lstat — nothing outside the root can be entered, and a
/// target that is itself a link stays "unknown" (file default). Any other
/// shape (`..` hops, nested or absolute targets) cannot be walked from a
/// single directory handle; those fall back to a metadata read of the
/// parent-relative path, whose only output is one is-directory bit.
fn target_is_directory(dir: &WinDir, target: &OsStr) -> bool {
    let path = Path::new(target);
    let mut components = path.components();
    if let (Some(std::path::Component::Normal(only)), None) = (components.next(), components.next())
    {
        return matches!(
            dir.symlink_metadata(only),
            Ok(EntryMeta {
                kind: EntryKind::Dir,
                ..
            })
        );
    }
    match handle_path(&dir.file) {
        Ok(parent) => std::fs::metadata(parent.join(path)).is_ok_and(|m| m.is_dir()),
        Err(_) => false,
    }
}

/// FILETIME (two u32 halves) → the i64 LARGE_INTEGER shape FILE_BASIC_INFO
/// wants. Used only to pass existing times back unchanged.
fn filetime_to_i64(ft: FILETIME) -> i64 {
    ((ft.dwHighDateTime as i64) << 32) | ft.dwLowDateTime as i64
}

/// Classify win32 attributes (I3; reparse = link-like, never followed).
fn kind_of_attributes(attributes: u32) -> EntryKind {
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        EntryKind::Symlink
    } else if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        EntryKind::Dir
    } else {
        EntryKind::File
    }
}

impl DirHandle for WinDir {
    fn open_root(path: &Path) -> io::Result<Self> {
        // Authority acquisition: the one ambient-path resolution in the
        // crate. Follows a symlinked root path like an ordinary path
        // resolution + open would (no OPEN_REPARSE_POINT here);
        // FILE_FLAG_BACKUP_SEMANTICS is what permits opening a directory.
        //
        // Through `std` rather than a raw `CreateFileW`: std prefixes a path
        // longer than MAX_PATH with `\?\`, so a project whose own path is
        // over 260 characters opens; the raw call refused it as "not found".
        // Everything below the root is opened one component at a time relative
        // to this handle and has no length limit of its own.
        use std::os::windows::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        Ok(WinDir { file })
    }

    /// Refusing to cross a mount is what every Windows open here already
    /// does: a volume mount point and a junction are reparse points, and
    /// `OBJ_DONT_REPARSE` refuses any reparse point at the named component
    /// (reported as the no-follow refusal, never a descent). So the
    /// no-cross-mount open IS the no-follow open; there is no weaker one to
    /// fall back to. (Linux needs `openat2` for the same guarantee because a
    /// bind mount is not a link.)
    fn open_subdir_no_xdev(&self, name: &OsStr) -> io::Result<Self> {
        self.open_subdir(name)
    }

    fn open_subdir(&self, name: &OsStr) -> io::Result<Self> {
        let file = nt_open(
            self.raw(),
            name,
            FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | FILE_ADD_FILE,
            FILE_OPEN,
            FILE_DIRECTORY_FILE,
        )?;
        Ok(WinDir { file })
    }

    fn try_clone(&self) -> io::Result<Self> {
        // Duplicate the SAME handle: no path resolution of any kind, and no
        // name for a caller to get wrong (`open_subdir(".")` is refused).
        let mut dup: HANDLE = ptr::null_mut();
        // Safety: source handle is live and valid; `dup` is an out-param;
        // SAME_ACCESS keeps the directory access mask.
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                self.raw(),
                GetCurrentProcess(),
                &mut dup,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // Safety: `dup` is a fresh valid handle; ownership transfers.
        Ok(WinDir {
            file: unsafe { File::from_raw_handle(dup) },
        })
    }

    fn open_file(&self, name: &OsStr) -> io::Result<File> {
        // FILE_SYNCHRONOUS_IO_NONALERT: std's File read/write use the
        // handle's maintained file position, which only a synchronous
        // handle has. SYNCHRONIZE must be EXPLICIT in DesiredAccess — the
        // NT validation of the synchronous flag reads the raw access mask,
        // before generic mapping (measured: GENERIC_READ alone →
        // STATUS_INVALID_PARAMETER).
        nt_open(
            self.raw(),
            name,
            GENERIC_READ | SYNCHRONIZE,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
        )
    }

    fn open_file_write(&self, name: &OsStr) -> io::Result<File> {
        nt_open(
            self.raw(),
            name,
            GENERIC_READ | GENERIC_WRITE | SYNCHRONIZE,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
        )
    }

    fn symlink_metadata(&self, name: &OsStr) -> io::Result<EntryMeta> {
        // Open with attributes-only access and NO type constraint (lstat
        // covers every kind); OBJ_DONT_REPARSE (inside nt_open) yields the
        // reparse point itself, never its target (C3).
        let file = nt_open_reparse(
            self.raw(),
            name,
            FILE_READ_ATTRIBUTES,
            FILE_OPEN,
            0,
            Reparse::OpenTheLink,
        )?;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
        // Safety: `info` is a live out-param of the right size.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(EntryMeta {
            kind: kind_of_attributes(info.dwFileAttributes),
            len: ((info.nFileSizeHigh as u64) << 32) | info.nFileSizeLow as u64,
            // win32 cannot observe POSIX modes (the capture omits the
            // field there), and the reparse
            // special-kind vocabulary is POSIX-only: both stay `None`.
            mode: None,
            special: None,
            facts: None,
        })
    }

    fn probe_replace(&self, name: &OsStr) -> io::Result<Option<ReplaceProbe>> {
        // Attributes first, through a handle that opens the entry itself (a
        // link is not followed): the read-only attribute is what makes a
        // delete or replace fail with an access error, and it is the one
        // refusal worth naming apart.
        let probe = match nt_open_reparse(
            self.raw(),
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
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
        // Safety: `info` is a live out-param of the right size.
        if unsafe { GetFileInformationByHandle(probe.as_raw_handle() as HANDLE, &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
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
                self.raw(),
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
                self.raw(),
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
            // ERROR_ACCESS_DENIED.
            Err(e) if e.raw_os_error() == Some(5) => Ok(Some(ReplaceProbe::Denied)),
            Err(e) => Err(e),
        }
    }

    fn entries(&self) -> io::Result<Vec<DirEntryInfo>> {
        self.find_entries(None)
    }

    /// The genuinely incremental enumeration:
    /// `NtQueryDirectoryFile` yields one bounded batch (64 KiB) per call and
    /// the entries are consumed one at a time, so the moment a `(limit + 1)`-th
    /// entry arrives the walk STOPS (QuotaExceeded) — at most `limit` entries
    /// are ever materialized and the listing beyond the limit is never
    /// consumed, the same discipline as the std backend's `read_dir`
    /// iterator. Without
    /// this override the trait default would slurp the whole directory and
    /// check after the fact — the memory bound would be a lie.
    fn entries_limited(&self, limit: u64) -> io::Result<Vec<DirEntryInfo>> {
        self.find_entries(Some(limit))
    }

    fn create_dir(&self, name: &OsStr) -> io::Result<()> {
        // FILE_CREATE == O_CREAT|O_EXCL: collision → STATUS_OBJECT_NAME_
        // COLLISION → ERROR_FILE_EXISTS → AlreadyExists, which RootedDir's
        // ensure_dir_all handles by re-opening (type-checking the winner).
        nt_open(
            self.raw(),
            name,
            FILE_LIST_DIRECTORY,
            FILE_CREATE,
            FILE_DIRECTORY_FILE,
        )?;
        Ok(())
    }

    fn create_staging(&self, name: &OsStr) -> io::Result<File> {
        // Exclusive, no-follow, non-directory: it must be impossible to
        // stage through an existing link (backend contract). Synchronous so
        // std's write_all sees a maintained file position.
        nt_open(
            self.raw(),
            name,
            // FILE_READ_ATTRIBUTES: the creator describes the file through this
            // very handle (`File::metadata`, the identity witness); GENERIC_WRITE
            // does not carry it, and without it every claim failed EACCES.
            GENERIC_WRITE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_CREATE,
            FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
        )
    }

    fn rename(&self, from: &OsStr, dest_dir: &Self, to: &OsStr) -> io::Result<()> {
        rename_impl(self, from, dest_dir, to, true)
    }

    fn rename_noreplace(&self, from: &OsStr, dest_dir: &Self, to: &OsStr) -> io::Result<()> {
        rename_impl(self, from, dest_dir, to, false)
    }

    fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
        // NT rmdir: open the directory ITSELF (no-follow) with DELETE and
        // mark it delete-on-close. A NON-EMPTY directory fails at open or
        // disposition time with a directory-not-empty status — that kernel
        // refusal IS the husk-pass guard, never a recursive removal.
        let file = nt_open_reparse(
            self.raw(),
            name,
            DELETE | SYNCHRONIZE,
            FILE_OPEN,
            FILE_DIRECTORY_FILE,
            Reparse::NoFollow,
        )?;
        mark_deleted(&file)
    }

    fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        // Open the entry ITSELF (no-follow: a link is unlinked as a link)
        // and mark it delete-on-close — the win32 unlink. A directory fails
        // the open (FILE_NON_DIRECTORY_FILE), never a recursive removal.
        let file = nt_open_reparse(
            self.raw(),
            name,
            DELETE | SYNCHRONIZE,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
            Reparse::OpenTheLink,
        )?;
        mark_deleted(&file)
    }

    fn open_file_for_removal(&self, name: &OsStr) -> io::Result<File> {
        // Read access (the caller compares content through this very handle)
        // plus DELETE, so that `remove_opened_file` can mark THIS file
        // deleted. No-follow like `remove_file`: a link is the link.
        //
        // WRITERS ARE KEPT OUT for as long as the handle is held: it shares
        // read and delete but not write, so no program can open the file for
        // writing between the caller's content check and the removal, and a
        // program that already has it open for writing (or mapped for
        // writing) makes THIS open fail with a sharing violation, which the
        // caller reports as a file in use rather than deleting its work.
        nt_open_shared(
            self.raw(),
            name,
            GENERIC_READ | DELETE | SYNCHRONIZE,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
            Reparse::NoFollow,
            FILE_SHARE_READ | FILE_SHARE_DELETE,
        )
    }

    fn remove_opened_file(&self, _name: &OsStr, opened: &File) -> io::Result<()> {
        mark_deleted(opened)
    }

    fn open_entry_for_removal(&self, name: &OsStr) -> io::Result<File> {
        // The entry itself (a link is opened, not followed), with DELETE so
        // that `remove_opened_file` marks THIS object deleted. No
        // FILE_NON_DIRECTORY_FILE: a directory symlink or a junction is a
        // directory by attribute and is removed as a link all the same; the
        // caller reads the attributes of the handle and refuses a real
        // directory. Everything is shared: the handle only pins the entry.
        nt_open_shared(
            self.raw(),
            name,
            DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_OPEN,
            FILE_SYNCHRONOUS_IO_NONALERT,
            Reparse::OpenTheLink,
            SHARE_ALL,
        )
    }

    fn sharing_conflict(&self, name: &OsStr) -> io::Result<SharingConflict> {
        // Two narrower opens, one at a time (a handle still open would be the
        // very conflict being looked for). The first asks for read access
        // while refusing writers, as the look does: it fails if a program has
        // the file open for writing. The second asks only for DELETE while
        // allowing everything: it fails if a program has the file open
        // without allowing deletion or replacement.
        let sharing_violation = |opened: io::Result<File>| match opened {
            Ok(_) => Ok(false),
            Err(e) if e.raw_os_error() == Some(32) => Ok(true),
            Err(e) => Err(e),
        };
        let writer = sharing_violation(nt_open_shared(
            self.raw(),
            name,
            FILE_READ_DATA | SYNCHRONIZE,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
            Reparse::NoFollow,
            FILE_SHARE_READ | FILE_SHARE_DELETE,
        ))?;
        let no_delete = sharing_violation(nt_open_shared(
            self.raw(),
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

    fn create_symlink(&self, target: &OsStr, name: &OsStr) -> io::Result<()> {
        // No handle-relative symlink creation exists in the public API
        // (I1): the link path is the pinned parent's CURRENT derived path
        // plus this one component. The target is stored verbatim — never
        // resolved, never containment-checked (A5). An existing entry at
        // `name` fails (CreateSymbolicLinkW never overwrites), which is
        // exactly the backend's EEXIST contract. ALLOW_UNPRIVILEGED_CREATE
        // asks for developer-mode links; without privilege or dev mode the
        // call fails ERROR_PRIVILEGE_NOT_HELD, the documented win32 limit
        // (a platform limit).
        //
        // FILE vs DIRECTORY link: win32 bakes the kind into the reparse
        // point at creation, and a file-kind link whose target is a
        // directory does not traverse. So the flag follows the target's
        // kind when the target ALREADY EXISTS (callers that create links
        // after the entries they name get this right); a missing target
        // keeps the file-kind default — nothing is guessed.
        let mut flags = SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE;
        if target_is_directory(self, target) {
            flags |= SYMBOLIC_LINK_FLAG_DIRECTORY;
        }
        let link = child_path(self, name)?;
        let link_wide = wide(&link);
        let target_wide = wide(target);
        // Safety: both buffers are live and NUL-terminated for the call.
        let ok = unsafe { CreateSymbolicLinkW(link_wide.as_ptr(), target_wide.as_ptr(), flags) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn chmod(&self, name: &OsStr, mode: u32) -> io::Result<()> {
        // fchmod discipline: open no-follow with attribute-write access and
        // set attributes ON THE HANDLE — a symlink swapped in before the
        // open fails no-follow-shaped instead of chmodding its target. The
        // only mode surface win32 has is the read-only attribute; map the
        // owner-write bit to it (documented in the module docs; no other
        // modes are observed on win32).
        let file = nt_open(
            self.raw(),
            name,
            FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES,
            FILE_OPEN,
            0,
        )?;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
        // Safety: `info` is a live out-param of the right size.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut attributes = info.dwFileAttributes;
        if mode & 0o200 == 0 {
            attributes |= FILE_ATTRIBUTE_READONLY;
        } else {
            attributes &= !FILE_ATTRIBUTE_READONLY;
        }
        let basic = FILE_BASIC_INFO {
            // Times are passed back unchanged.
            CreationTime: filetime_to_i64(info.ftCreationTime),
            LastAccessTime: filetime_to_i64(info.ftLastAccessTime),
            LastWriteTime: filetime_to_i64(info.ftLastWriteTime),
            ChangeTime: filetime_to_i64(info.ftLastWriteTime),
            FileAttributes: attributes,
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
        Ok(())
    }

    fn sync_dir(&self) -> io::Result<bool> {
        // The documented win32 answer (R5):
        // no directory fsync exists; the file-level fsync + atomic rename
        // still hold and PublishOutcome.dir_synced reports false honestly.
        Ok(false)
    }

    fn identity(&self) -> io::Result<HandleIdentity> {
        // Volume serial + file index: the win32 witness shape (R2).
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
        // Safety: `info` is a live out-param of the right size.
        if unsafe { GetFileInformationByHandle(self.raw(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(HandleIdentity {
            device: info.dwVolumeSerialNumber as u64,
            inode: ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
        })
    }
}

/// Test hook: force the extended ("POSIX semantics") call of `op`
/// (`posix-unlink` or `posix-rename`) to fail with this Win32 error code, so
/// the fallback to the legacy call, and the refusal to fall back on any other
/// error, can be tested without a volume that lacks the extended call. Set
/// `CHECKPOINT_RS_FORCE_WIN32_ERROR=<op>=<code>`; it is live ONLY with
/// `CHECKPOINT_ALLOW_TEST_HOOKS=1` (the gate the other test hooks use), and
/// can only make a call fail, never succeed.
fn forced_win32_error(op: &str) -> Option<i32> {
    if std::env::var_os("CHECKPOINT_ALLOW_TEST_HOOKS").is_none_or(|gate| gate != "1") {
        return None;
    }
    let spec = std::env::var("CHECKPOINT_RS_FORCE_WIN32_ERROR").ok()?;
    let (name, code) = spec.split_once('=')?;
    if name != op {
        return None;
    }
    code.parse().ok()
}

/// The Win32 codes that mean "this volume or this Windows does not know the
/// extended (POSIX-semantics) call": ERROR_INVALID_FUNCTION (1),
/// ERROR_NOT_SUPPORTED (50), ERROR_INVALID_PARAMETER (87). Only these fall back
/// to the legacy call; a sharing violation, an access error or a non-empty
/// directory is the answer and is returned.
fn extended_unsupported(code: Option<i32>) -> bool {
    matches!(code, Some(1 | 50 | 87))
}

/// Unlink the file or empty directory `file` is a handle to (it must have been
/// opened with DELETE access).
///
/// POSIX semantics are asked for first (`FILE_DISPOSITION_FLAG_POSIX_SEMANTICS`,
/// Windows 10 1709 on NTFS): the name leaves the directory at once even while
/// other handles are open, those handles keep reading the unlinked file, and
/// the name can be recreated immediately. The legacy disposition
/// (`FileDispositionInfo`) leaves the name "delete pending" until the last
/// handle closes: it stays listed but cannot be opened (ERROR_ACCESS_DENIED),
/// which made a pack that GC or a merge had just removed unreadable, and
/// unrecreatable, for as long as any reader held it.
///
/// Another process's handle opened WITHOUT FILE_SHARE_DELETE still makes the
/// DELETE open fail (a sharing violation) before this runs: nothing is
/// removed. Only "this filesystem does not know the extended disposition"
/// falls back to the legacy one (the same effect, the old delay); every other
/// error, a non-empty directory and a read-only file included, is returned.
fn mark_deleted(file: &File) -> io::Result<()> {
    let extended = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    };
    let first: io::Result<()> = match forced_win32_error("posix-unlink") {
        Some(code) => Err(io::Error::from_raw_os_error(code)),
        // Safety: `extended` is a live struct of the declared size and `file`
        // owns a valid handle for the call.
        None => {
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
        }
    };
    match first {
        Ok(()) => return Ok(()),
        // ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED, ERROR_INVALID_PARAMETER:
        // the volume or the OS predates the extended disposition.
        Err(error) if !extended_unsupported(error.raw_os_error()) => return Err(error),
        Err(_) => {}
    }
    let legacy = FILE_DISPOSITION_INFO { DeleteFile: 1 };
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
}

/// NTSTATUS `STATUS_NO_MORE_FILES` / `STATUS_NO_SUCH_FILE`: the end of a
/// directory listing.
const STATUS_NO_MORE_FILES: u32 = 0x8000_0006;
const STATUS_NO_SUCH_FILE: u32 = 0xC000_000F;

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
fn rename_impl(
    source: &WinDir,
    from: &OsStr,
    dest_dir: &WinDir,
    to: &OsStr,
    replace: bool,
) -> io::Result<()> {
    // The destination is a single plain name; the kernel treats a relative
    // `FileName` with separators as a path below `RootDirectory`.
    check_component(to)?;
    let file = nt_open(
        source.raw(),
        from,
        DELETE | SYNCHRONIZE,
        FILE_OPEN,
        FILE_SYNCHRONOUS_IO_NONALERT,
    )?;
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
    let mut set = |class: FILE_INFORMATION_CLASS, flags: u32| -> NTSTATUS {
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
    checkpoint_format::seam::pause_point("fs:rename-prepared-before-call");
    let first: io::Result<()> = match forced_win32_error("posix-rename") {
        Some(code) => Err(io::Error::from_raw_os_error(code)),
        None => {
            let status = set(FileRenameInformationEx, extended_flags);
            if status >= 0 {
                Ok(())
            } else {
                Err(rename_err(status))
            }
        }
    };
    match first {
        Ok(()) => return Ok(()),
        Err(error) if !extended_unsupported(error.raw_os_error()) => return Err(error),
        Err(_) => {}
    }
    // The legacy rename: the first byte of the union is `ReplaceIfExists`.
    let status = set(FileRenameInformation, u32::from(replace));
    if status < 0 {
        return Err(rename_err(status));
    }
    Ok(())
}

/// A failed rename's error. A file renamed over a directory is
/// STATUS_FILE_IS_A_DIRECTORY from the POSIX-semantics call, which [`nt_err`]
/// spells ERROR_DIRECTORY (a wrong-type answer, right for an open). The same
/// refusal has always read ERROR_ACCESS_DENIED (`EACCES`) from a Windows
/// rename, and the restore's directory-in-the-way handling and its tests know
/// it by that spelling, so it keeps it.
fn rename_err(status: NTSTATUS) -> io::Error {
    if status as u32 == STATUS_FILE_IS_A_DIRECTORY {
        return io::Error::from_raw_os_error(5);
    }
    nt_err(status)
}

#[cfg(test)]
#[path = "windows_impl/tests.rs"]
mod tests;
