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
//! - I1. Every walking lookup resolves ONE component relative to THIS
//!   directory's handle (`OBJECT_ATTRIBUTES.RootDirectory` + counted
//!   `ObjectName`). No absolute path is re-resolved after `open_root` for
//!   walking, staging, rename, delete, metadata, or chmod (C2/R1). The two
//!   documented exceptions — enumeration (`FindFirstFileW`) and link
//!   creation (`CreateSymbolicLinkW`) — have no handle-relative public API;
//!   they derive the parent's CURRENT path from its handle
//!   (`GetFinalPathNameByHandleW`) at call time and append exactly one
//!   component, so a renamed ancestor cannot redirect them to a stale
//!   location. The residual query→call window (an attacker racing a
//!   rename-and-replant of the derived path) is recorded honestly here: it
//!   requires rename authority over the tree itself, and the authority
//!   layer's witness/revalidate pattern (R2) is the mitigation.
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
    NtCreateFile, FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
    FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, GetLastError, RtlNtStatusToDosError, DUPLICATE_SAME_ACCESS,
    ERROR_CANT_RESOLVE_FILENAME as WIN_ERROR_CANT_RESOLVE_FILENAME,
    ERROR_DIRECTORY as WIN_ERROR_DIRECTORY, ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER,
    ERROR_NO_MORE_FILES, FILETIME, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    NTSTATUS, STATUS_REPARSE_POINT_ENCOUNTERED, STATUS_STOPPED_ON_SYMLINK, STILL_ACTIVE,
    UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, CreateSymbolicLinkW, FileBasicInfo, FileDispositionInfo, FileDispositionInfoEx,
    FileIdInfo, FileRenameInfo, FindClose, FindFirstFileW, FindNextFileW,
    GetFileInformationByHandle, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
    SetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ACCESS_RIGHTS,
    FILE_ADD_FILE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
    FILE_RENAME_INFO, FILE_SHARE_DELETE, FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_TRAVERSE, FILE_WRITE_ATTRIBUTES, OPEN_EXISTING,
    SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE, SYMBOLIC_LINK_FLAG_DIRECTORY, SYNCHRONIZE,
    WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::Kernel::{OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use super::{DirEntryInfo, DirHandle, EntryKind, EntryMeta, HandleIdentity, PublicationIdentity};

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

    /// The FindFirstFileW/FindNextFileW walk shared by `entries` and
    /// `entries_limited`. No handle-relative enumeration exists in the
    /// public API (I1): derive the pinned directory's current path and
    /// append `\*`. With `Some(limit)`, the walk stops the moment a
    /// `(limit + 1)`-th entry shows up — incremental, never a slurp.
    fn find_entries(&self, limit: Option<u64>) -> io::Result<Vec<DirEntryInfo>> {
        let mut pattern = handle_path(&self.file)?.into_os_string();
        pattern.push("\\*");
        let wide = wide(&pattern);
        let mut data: WIN32_FIND_DATAW = unsafe { zeroed() };
        // Safety: `wide` and `data` are live, correctly sized buffers.
        let search = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
        if search == INVALID_HANDLE_VALUE {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
                return Ok(Vec::new()); // empty directory
            }
            return Err(e);
        }
        let mut out = Vec::new();
        loop {
            let len = data
                .cFileName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(data.cFileName.len());
            let name = OsString::from_wide(&data.cFileName[..len]);
            if name != "." && name != ".." {
                #[cfg(test)]
                if limit.is_some() {
                    ENTRIES_LIMITED_READ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                if let Some(limit) = limit {
                    if out.len() as u64 >= limit {
                        // The (limit + 1)-th entry: stop NOW. Safety: `search`
                        // is a live find handle.
                        unsafe { FindClose(search) };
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
                    kind: kind_of_attributes(data.dwFileAttributes),
                });
            }
            // Safety: `search` is a live find handle; `data` stays valid.
            if unsafe { FindNextFileW(search, &mut data) } == 0 {
                let e = io::Error::last_os_error();
                unsafe { FindClose(search) };
                if e.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                    return Ok(out);
                }
                return Err(e);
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
    // Counted UTF-16 WITHOUT trailing NUL: UNICODE_STRING is length-bound.
    // `RootedDir` validated the name before it reached here (I4).
    let name_wide: Vec<u16> = name.encode_wide().collect();
    let byte_len = (name_wide.len() * 2) as u16;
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
            SHARE_ALL, // open with full sharing, like other tools do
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
        let wide = wide(path.as_os_str());
        // Safety: `wide` is a live NUL-terminated buffer for the call.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ,
                SHARE_ALL,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // Safety: a valid handle from a successful CreateFileW; ownership
        // transfers to the File.
        Ok(WinDir {
            file: unsafe { File::from_raw_handle(handle) },
        })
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
        if name == "." {
            // RootedDir's handle-clone idiom. Duplicate the SAME handle:
            // no path resolution of any kind.
            let mut dup: HANDLE = ptr::null_mut();
            // Safety: source handle is live and valid; `dup` is an
            // out-param; SAME_ACCESS keeps the directory access mask.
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
            return Ok(WinDir {
                file: unsafe { File::from_raw_handle(dup) },
            });
        }
        let file = nt_open(
            self.raw(),
            name,
            FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | FILE_ADD_FILE,
            FILE_OPEN,
            FILE_DIRECTORY_FILE,
        )?;
        Ok(WinDir { file })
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

    fn entries(&self) -> io::Result<Vec<DirEntryInfo>> {
        self.find_entries(None)
    }

    /// The genuinely incremental enumeration:
    /// `FindFirstFileW`/`FindNextFileW` yield one entry per
    /// call, so the moment a `(limit + 1)`-th entry arrives the walk STOPS
    /// (FindClose, QuotaExceeded) — at most `limit` entries are ever
    /// materialized and the listing beyond the limit is never consumed, the
    /// same discipline as the std backend's `read_dir` iterator. Without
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
        /*
        // Open the entry no-follow (DELETE access is what rename requires),
        // then FileRenameInfo on that handle. The RootDirectory-relative
        // form measured ERROR_INVALID_PARAMETER on the leg machine, so the
        // destination is the pinned dest handle's CURRENT derived path plus
        // this one validated component (the documented I1 exception class,
        // same as entries/create_symlink) — still destination-local in
        // practice, with the residual rename-and-replant window recorded in
        // the module docs. ReplaceIfExists matches POSIX rename-over and
        // the usual atomic replace.
        let file = nt_open(
            self.raw(),
            from,
            DELETE | SYNCHRONIZE,
            FILE_OPEN,
            FILE_SYNCHRONOUS_IO_NONALERT,
        )?;
        let target = child_path(dest_dir, to)?;
        let name_wide: Vec<u16> = target.encode_wide().collect();
        let byte_len = (name_wide.len() * 2) as u32;
        // Variable-size struct: header + the counted wide name. The buffer
        // is u64-allocated so the HANDLE member is properly aligned.
        let size = size_of::<FILE_RENAME_INFO>() - size_of::<u16>() + byte_len as usize;
        let mut buf = vec![0u64; size.div_ceil(8)];
        // Safety: `buf` is aligned and at least the struct size plus the
        // declared name bytes; fields are written before the call; the name
        // copy stays within the allocation.
        unsafe {
            let info = buf.as_mut_ptr() as *mut FILE_RENAME_INFO;
            (*info).Anonymous.ReplaceIfExists = 1;
            (*info).RootDirectory = ptr::null_mut(); // FileName is fully qualified
            (*info).FileNameLength = byte_len;
            ptr::copy_nonoverlapping(
                name_wide.as_ptr(),
                (*info).FileName.as_mut_ptr(),
                name_wide.len(),
            );
            if SetFileInformationByHandle(
                file.as_raw_handle() as HANDLE,
                FileRenameInfo,
                buf.as_ptr() as *const core::ffi::c_void,
                size as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(()) */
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
    // Safety: `extended` is a live struct of the declared size and `file`
    // owns a valid handle for the call.
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as HANDLE,
            FileDispositionInfoEx,
            &extended as *const FILE_DISPOSITION_INFO_EX as *const core::ffi::c_void,
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    } != 0
    {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    // ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED, ERROR_INVALID_PARAMETER:
    // the volume or the OS predates the extended disposition.
    if !matches!(error.raw_os_error(), Some(1 | 50 | 87)) {
        return Err(error);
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

fn rename_impl(
    source: &WinDir,
    from: &OsStr,
    dest_dir: &WinDir,
    to: &OsStr,
    replace: bool,
) -> io::Result<()> {
    let file = nt_open(
        source.raw(),
        from,
        DELETE | SYNCHRONIZE,
        FILE_OPEN,
        FILE_SYNCHRONOUS_IO_NONALERT,
    )?;
    let target = child_path(dest_dir, to)?;
    let name_wide: Vec<u16> = target.encode_wide().collect();
    let byte_len = (name_wide.len() * 2) as u32;
    let size = size_of::<FILE_RENAME_INFO>() - size_of::<u16>() + byte_len as usize;
    let mut buf = vec![0u64; size.div_ceil(8)];
    unsafe {
        let info = buf.as_mut_ptr() as *mut FILE_RENAME_INFO;
        (*info).Anonymous.ReplaceIfExists = u8::from(replace);
        (*info).RootDirectory = ptr::null_mut();
        (*info).FileNameLength = byte_len;
        ptr::copy_nonoverlapping(
            name_wide.as_ptr(),
            (*info).FileName.as_mut_ptr(),
            name_wide.len(),
        );
        if SetFileInformationByHandle(
            file.as_raw_handle() as HANDLE,
            FileRenameInfo,
            buf.as_ptr() as *const core::ffi::c_void,
            size as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "windows_impl/tests.rs"]
mod tests;
