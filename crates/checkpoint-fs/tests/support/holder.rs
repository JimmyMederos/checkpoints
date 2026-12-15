//! Real child processes that hold a tree (Windows), for the holder scan's
//! tests. A child is this test binary again, running only its `holder_child`
//! test with `hold=` and a `path=` or more among its arguments: libtest takes those for
//! filters that match nothing.
//!
//! No sleeps and no strays: the child says on its standard output when it
//! holds, and lets go and exits when its standard input ends, which happens
//! when the test drops it and when the test process dies.

#![allow(dead_code)]

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::AppLocker::{
    SaferCloseLevel, SaferComputeTokenFromLevel, SaferCreateLevel, SAFER_LEVELID_NORMALUSER,
    SAFER_LEVEL_OPEN, SAFER_SCOPEID_USER,
};
use windows_sys::Win32::Security::{
    SetTokenInformation, TokenIntegrityLevel, SAFER_LEVEL_HANDLE, SID, SID_AND_ATTRIBUTES,
    SID_IDENTIFIER_AUTHORITY, TOKEN_MANDATORY_LABEL,
};
use windows_sys::Win32::Storage::FileSystem::{
    FileBasicInfo, ReadDirectoryChangesW, SetFileInformationByHandle, FILE_BASIC_INFO,
    FILE_FLAG_OVERLAPPED, FILE_NOTIFY_CHANGE_FILE_NAME,
};
use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, FILE_MAP_READ, FILE_MAP_WRITE, PAGE_READONLY, PAGE_READWRITE,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessAsUserW, WaitForSingleObject, CREATE_NO_WINDOW, PROCESS_INFORMATION,
    STARTF_USESTDHANDLES, STARTUPINFOW,
};
use windows_sys::Win32::System::IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED};

pub const GENERIC_READ: u32 = 0x8000_0000;
pub const READ_WRITE: u32 = 0xC000_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
/// FILE_FLAG_OPEN_REPARSE_POINT: the entry itself.
const OPEN_THE_LINK: u32 = 0x0020_0000;
const READY: &str = "HOLDER-SAYS ";

/// What a child does with each path it is given.
#[derive(Debug, Clone, Copy)]
pub enum Hold {
    /// Makes it its working directory.
    Cwd,
    /// Opens it (a file, a directory or a stream): access, share mode.
    Open(u32, u32),
    /// Opens the link itself, for its attributes, sharing everything.
    OpenLink,
    /// Waits for changes in it.
    Watch,
    /// Maps it and closes the file and mapping handles.
    View { writable: bool },
    /// Loads it as a DLL.
    Load,
    /// Runs, and does nothing: the path is the program itself.
    Run,
    /// Opens it, shares everything, and has a lease on it.
    Lease(Lease, Break),
    /// The same, but it allows others only to read.
    ReadersLease(Lease, Break),
    /// Scans the tree there and says what it found.
    Scan,
}

/// What a program asks to be told before anyone else opens or removes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lease {
    /// A writer's batch oplock.
    Batch,
    /// A reader's filter oplock.
    Filter,
    /// A reader's read-handle lease; on a directory too.
    ReadHandle,
    /// A writer's read-write-handle lease, as the file server has for a
    /// client.
    ReadWriteHandle,
}

/// What it does when it is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Break {
    /// Nothing, ever.
    Ignored,
    /// Closes the file after so many milliseconds.
    Closes(u32),
}

impl Hold {
    fn spell(self) -> String {
        match self {
            Hold::Cwd => "cwd".into(),
            Hold::Open(access, share) => format!("open:{access}:{share}"),
            Hold::OpenLink => "link".into(),
            Hold::Watch => "watch".into(),
            Hold::View { writable } => format!("view:{writable}"),
            Hold::Load => "load".into(),
            Hold::Run => "run".into(),
            Hold::Lease(lease, at_break) | Hold::ReadersLease(lease, at_break) => {
                let kind = match self {
                    Hold::Lease(..) => "lease",
                    _ => "readers",
                };
                let lease = match lease {
                    Lease::Batch => 0,
                    Lease::Filter => 1,
                    Lease::ReadHandle => 2,
                    Lease::ReadWriteHandle => 3,
                };
                match at_break {
                    Break::Ignored => format!("{kind}:{lease}:0:0"),
                    Break::Closes(after) => format!("{kind}:{lease}:1:{after}"),
                }
            }
            Hold::Scan => "scan".into(),
        }
    }

    fn read(text: &str) -> Hold {
        let mut parts = text.split(':');
        let kind = parts.next().unwrap();
        let mut number = || parts.next().unwrap().parse().unwrap();
        match kind {
            "cwd" => Hold::Cwd,
            "open" => Hold::Open(number(), number()),
            "link" => Hold::OpenLink,
            "watch" => Hold::Watch,
            "view" => Hold::View {
                writable: text.ends_with("true"),
            },
            "load" => Hold::Load,
            "run" => Hold::Run,
            "lease" | "readers" => {
                let lease = [
                    Lease::Batch,
                    Lease::Filter,
                    Lease::ReadHandle,
                    Lease::ReadWriteHandle,
                ][number() as usize];
                let at_break = match (number(), number()) {
                    (0, _) => Break::Ignored,
                    (_, after) => Break::Closes(after),
                };
                match kind {
                    "lease" => Hold::Lease(lease, at_break),
                    _ => Hold::ReadersLease(lease, at_break),
                }
            }
            "scan" => Hold::Scan,
            _ => panic!("{text}"),
        }
    }
}

/// A live child, which holds until it is dropped or [`Holder::release`]d.
pub struct Holder {
    pub pid: u32,
    /// What it said when it was ready.
    pub said: String,
    process: OwnedHandle,
    stdin: Option<File>,
    _stdout: BufReader<File>,
}

impl Holder {
    /// A child with this process's own token.
    pub fn new(hold: Hold, path: &Path) -> Holder {
        Holder::from_program(&std::env::current_exe().unwrap(), hold, path)
    }

    /// One child that holds every one of `paths`.
    pub fn of_all(hold: Hold, paths: &[&Path]) -> Holder {
        Holder::spawn(&std::env::current_exe().unwrap(), hold, paths)
    }

    /// [`Holder::new`], running `program` (a copy of this one).
    pub fn from_program(program: &Path, hold: Hold, path: &Path) -> Holder {
        Holder::spawn(program, hold, &[path])
    }

    fn spawn(program: &Path, hold: Hold, paths: &[&Path]) -> Holder {
        use std::process::{Command, Stdio};
        let mut child = Command::new(program)
            .args(arguments(hold, paths))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = OwnedHandle::from(child.stdin.take().unwrap());
        let stdout = OwnedHandle::from(child.stdout.take().unwrap());
        let pid = child.id();
        Holder::ready(pid, child.into(), stdin.into(), stdout.into())
    }

    /// A child with a standard user's token: this user's, with Administrators
    /// only for denials, no privileges and medium integrity, as an unelevated
    /// program of an administrator has it. No account is made.
    pub fn as_standard_user(hold: Hold, path: &Path) -> Holder {
        let token = standard_token();
        let (their_stdin, stdin) = std::io::pipe().unwrap();
        let (stdout, their_stdout) = std::io::pipe().unwrap();
        let mut line = vec![format!(
            "\"{}\"",
            std::env::current_exe().unwrap().display()
        )];
        line.extend(arguments(hold, &[path]).map(|argument| format!("\"{argument}\"")));
        let mut line: Vec<u16> = line.join(" ").encode_utf16().chain([0]).collect();
        // SAFETY: both structs are plain data, for which zero is valid; every
        // pointer is live for its call, and the command line is writable and
        // NUL-terminated. The process and thread handles the call returns are
        // owned here and closed once.
        let (pid, process) = unsafe {
            for theirs in [their_stdin.as_raw_handle(), their_stdout.as_raw_handle()] {
                let ok = SetHandleInformation(theirs, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
                assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
            }
            let mut startup: STARTUPINFOW = std::mem::zeroed();
            startup.cb = size_of::<STARTUPINFOW>() as u32;
            startup.dwFlags = STARTF_USESTDHANDLES;
            startup.hStdInput = their_stdin.as_raw_handle();
            startup.hStdOutput = their_stdout.as_raw_handle();
            startup.hStdError = their_stdout.as_raw_handle();
            let mut made: PROCESS_INFORMATION = std::mem::zeroed();
            let ok = CreateProcessAsUserW(
                token.as_raw_handle(),
                null(),
                line.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_NO_WINDOW,
                null(),
                null(),
                &startup,
                &mut made,
            );
            assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
            drop(OwnedHandle::from_raw_handle(made.hThread));
            (
                made.dwProcessId,
                OwnedHandle::from_raw_handle(made.hProcess),
            )
        };
        drop((their_stdin, their_stdout));
        let (stdin, stdout) = (OwnedHandle::from(stdin), OwnedHandle::from(stdout));
        Holder::ready(pid, process, stdin.into(), stdout.into())
    }

    fn ready(pid: u32, process: OwnedHandle, stdin: File, stdout: File) -> Holder {
        let mut stdout = BufReader::new(stdout);
        let mut seen = String::new();
        let said = loop {
            let mut line = String::new();
            if stdout.read_line(&mut line).unwrap() == 0 {
                panic!("the child ended before it held anything: {seen}");
            }
            // libtest writes "test holder_child ... " before it, on one line.
            if let Some((_, said)) = line.split_once(READY) {
                break said.trim().to_string();
            }
            seen += &line;
        };
        Holder {
            pid,
            said,
            process,
            stdin: Some(stdin),
            _stdout: stdout,
        }
    }

    /// Have it let go, and wait until it has exited.
    pub fn release(mut self) {
        self.let_go();
    }

    fn let_go(&mut self) {
        drop(self.stdin.take());
        // SAFETY: the process handle is owned by `self`.
        let ended = unsafe { WaitForSingleObject(self.process.as_raw_handle(), 60_000) };
        if ended != WAIT_OBJECT_0 && !std::thread::panicking() {
            panic!("child {} did not end with its standard input", self.pid);
        }
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        if self.stdin.is_some() {
            self.let_go();
        }
    }
}

fn arguments(hold: Hold, paths: &[&Path]) -> impl Iterator<Item = String> {
    // `holder_child` stands next to this module in the binary that includes
    // it; libtest names a test without the crate.
    let here = module_path!();
    let (_, beside) = here.split_once("::").unwrap();
    let test = match beside.rsplit_once("::") {
        Some((module, _)) => format!("{module}::holder_child"),
        None => "holder_child".to_string(),
    };
    let paths: Vec<String> = paths
        .iter()
        .map(|path| format!("path={}", path.display()))
        .collect();
    [
        test,
        "--exact".into(),
        "--nocapture".into(),
        "--test-threads=1".into(),
        format!("hold={}", hold.spell()),
    ]
    .into_iter()
    .chain(paths)
}

/// The child's side. Does nothing in a normal run of the tests.
pub fn child(scan: impl Fn(&Path) -> String) {
    let arguments = |key: &'static str| {
        std::env::args().filter_map(move |a| a.strip_prefix(key).map(String::from))
    };
    let Some(hold) = arguments("hold=").next() else {
        return;
    };
    let mut said = "holding".to_string();
    let mut held: Vec<File> = Vec::new();
    for path in arguments("path=") {
        let path = Path::new(&path);
        match Hold::read(&hold) {
            Hold::Cwd => std::env::set_current_dir(path).unwrap(),
            Hold::Open(access, share) => held.push(open(path, access, share, BACKUP_SEMANTICS)),
            Hold::OpenLink => held.push(open(path, 0x80, 7, BACKUP_SEMANTICS | OPEN_THE_LINK)),
            Hold::Watch => held.push(watch(path)),
            Hold::View { writable } => map(path, writable),
            Hold::Load => load(path),
            Hold::Run => {}
            Hold::Lease(lease, at_break) => held.extend(take_lease(path, 7, lease, at_break)),
            Hold::ReadersLease(lease, at_break) => {
                held.extend(take_lease(path, 1, lease, at_break))
            }
            Hold::Scan => said = scan(path),
        }
    }
    println!("{READY}{said}");
    std::io::stdout().flush().unwrap();
    // The parent lets go of the pipe, or is gone.
    let _ = std::io::stdin().read_to_end(&mut Vec::new());
    drop(held);
}

fn open(path: &Path, access: u32, share: u32, flags: u32) -> File {
    OpenOptions::new()
        .access_mode(access)
        .share_mode(share)
        .custom_flags(flags)
        .open(path)
        .unwrap()
}

fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn load(path: &Path) {
    // SAFETY: a NUL-terminated path; the module stays until the child exits.
    let module = unsafe { LoadLibraryW(wide(path).as_ptr()) };
    assert!(!module.is_null(), "{}", std::io::Error::last_os_error());
}

/// Map `path` and close both handles: only the view is left, until the child
/// exits.
fn map(path: &Path, writable: bool) {
    let file = OpenOptions::new()
        .read(true)
        .write(writable)
        .open(path)
        .unwrap();
    let (protect, access) = if writable {
        (PAGE_READWRITE, FILE_MAP_WRITE)
    } else {
        (PAGE_READONLY, FILE_MAP_READ)
    };
    // SAFETY: a mapping of a live file handle, closed once its view is made.
    unsafe {
        let mapping = CreateFileMappingW(file.as_raw_handle(), null(), protect, 0, 0, null());
        assert!(!mapping.is_null(), "{}", std::io::Error::last_os_error());
        let view = MapViewOfFile(mapping, access, 0, 0, 0);
        assert!(!view.Value.is_null(), "{}", std::io::Error::last_os_error());
        drop(OwnedHandle::from_raw_handle(mapping));
    }
}

/// A pending directory watch, as a file watcher keeps one.
fn watch(path: &Path) -> File {
    let flags = BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED;
    let directory = open(path, 1 /* FILE_LIST_DIRECTORY */, 7, flags);
    // Written when the watch completes: they live as long as the child.
    let buffer: &'static mut [u32] = Vec::leak(vec![0; 1024]);
    // SAFETY: a directory handle opened for overlapped use; the buffer and the
    // OVERLAPPED (plain data, for which zero is valid) are never freed.
    let ok = unsafe {
        let overlapped = Box::leak(Box::new(std::mem::zeroed()));
        ReadDirectoryChangesW(
            directory.as_raw_handle(),
            buffer.as_mut_ptr().cast(),
            size_of_val(buffer) as u32,
            1,
            FILE_NOTIFY_CHANGE_FILE_NAME,
            null_mut(),
            overlapped,
            None,
        )
    };
    assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
    directory
}

/// A granted lease on `path`: the file to keep open, or none when a thread
/// waits for the break and closes it then.
fn take_lease(path: &Path, share: u32, lease: Lease, at_break: Break) -> Option<File> {
    const FSCTL_REQUEST_BATCH_OPLOCK: u32 = 0x0009_0008;
    const FSCTL_REQUEST_FILTER_OPLOCK: u32 = 0x0009_005c;
    const FSCTL_REQUEST_OPLOCK: u32 = 0x0009_0240;
    const ERROR_IO_PENDING: i32 = 997;
    // REQUEST_OPLOCK_INPUT_BUFFER: version and length, the level, "request".
    let input = |level: u32| {
        [1 | (12 << 16), level, 1]
            .map(u32::to_le_bytes)
            .concat()
            .leak()
    };
    let (access, request, input): (u32, u32, &[u8]) = match lease {
        Lease::Batch => (READ_WRITE, FSCTL_REQUEST_BATCH_OPLOCK, &[]),
        Lease::Filter => (GENERIC_READ, FSCTL_REQUEST_FILTER_OPLOCK, &[]),
        Lease::ReadHandle => (GENERIC_READ, FSCTL_REQUEST_OPLOCK, input(1 | 2)),
        Lease::ReadWriteHandle => (READ_WRITE, FSCTL_REQUEST_OPLOCK, input(1 | 2 | 4)),
    };
    let file = open(path, access, share, FILE_FLAG_OVERLAPPED | BACKUP_SEMANTICS);
    // Written when the lease breaks: it lives as long as the child.
    // SAFETY: plain data, for which zero is valid.
    let overlapped: &'static mut OVERLAPPED = Box::leak(Box::new(unsafe { std::mem::zeroed() }));
    let overlapped: *mut OVERLAPPED = overlapped;
    let error = control(&file, request, input, overlapped).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(ERROR_IO_PENDING), "{error}");
    let Break::Closes(after) = at_break else {
        return Some(file);
    };
    let overlapped = overlapped as usize;
    std::thread::spawn(move || {
        let mut written = 0;
        // SAFETY: the request made above on this handle, whose OVERLAPPED is
        // never freed.
        unsafe { GetOverlappedResult(file.as_raw_handle(), overlapped as _, &mut written, 1) };
        std::thread::sleep(std::time::Duration::from_millis(after.into()));
        drop(file);
    });
    None
}

/// A reparse tag that is nobody's and no link's, with the bit that lets a
/// folder which carries it hold entries, as a cloud placeholder's has.
pub const FOREIGN_TAG: u32 = 0x1000_c0de;

/// Set every time of `path` itself (the change time too, which no ordinary
/// tool sets) to `ticks`, 100 ns since 1601.
pub fn set_all_times(path: &Path, ticks: i64) {
    let file = open(path, 0x100, 7, BACKUP_SEMANTICS | OPEN_THE_LINK);
    let times = FILE_BASIC_INFO {
        CreationTime: ticks,
        LastAccessTime: ticks,
        LastWriteTime: ticks,
        ChangeTime: ticks,
        FileAttributes: 0,
    };
    // SAFETY: the structure of this class, with its size; the handle is open.
    let set = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle().cast(),
            FileBasicInfo,
            std::ptr::from_ref(&times).cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    assert_ne!(set, 0, "{}", std::io::Error::last_os_error());
}

/// A file or folder with a [`FOREIGN_TAG`] reparse point, which is taken away
/// again when this is dropped, so a failed test leaves nothing that cannot be
/// removed. An entry that is gone by then needs nothing.
pub struct ForeignPoint(std::path::PathBuf);

impl ForeignPoint {
    pub fn set(path: &Path) -> ForeignPoint {
        foreign_reparse_point(path, true);
        ForeignPoint(path.to_path_buf())
    }

    /// Take it away now; the entry may have moved to `path`.
    pub fn remove_at(mut self, path: &Path) {
        self.0 = path.to_path_buf();
    }
}

impl Drop for ForeignPoint {
    fn drop(&mut self) {
        if std::fs::symlink_metadata(&self.0).is_ok() {
            foreign_reparse_point(&self.0, false);
        }
    }
}

fn foreign_reparse_point(path: &Path, set: bool) {
    const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00a4;
    const FSCTL_DELETE_REPARSE_POINT: u32 = 0x0009_00ac;
    let file = open(path, READ_WRITE, 7, BACKUP_SEMANTICS | OPEN_THE_LINK);
    // REPARSE_GUID_DATA_BUFFER: the tag, the data's length, reserved, a GUID,
    // and no data.
    let mut point = FOREIGN_TAG.to_le_bytes().to_vec();
    point.extend([0; 4]);
    point.extend([0x5a; 16]);
    let code = if set {
        FSCTL_SET_REPARSE_POINT
    } else {
        FSCTL_DELETE_REPARSE_POINT
    };
    control(&file, code, &point, null_mut()).unwrap();
}

/// `overlapped`: null, or live until the request completes; the count of
/// bytes is then the system's to write there and not asked for here.
fn control(
    file: &File,
    code: u32,
    input: &[u8],
    overlapped: *mut OVERLAPPED,
) -> std::io::Result<()> {
    let mut returned = 0;
    // Written when an overlapped request completes: it lives as long as the
    // process, which is short (a child, or a test).
    let output: &'static mut [u32] = Vec::leak(vec![0; 6]);
    // Only FSCTL_REQUEST_OPLOCK takes one; the others refuse it.
    let room = if overlapped.is_null() || input.is_empty() {
        0
    } else {
        24
    };
    // SAFETY: `input` is live for the length passed (the callers that pass an
    // OVERLAPPED leak it) and `output` for ever; the callers keep to what is
    // said of `overlapped`.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            code,
            input.as_ptr().cast(),
            input.len() as u32,
            output.as_mut_ptr().cast(),
            room,
            if overlapped.is_null() {
                &mut returned
            } else {
                null_mut()
            },
            overlapped,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// This process's token as the NORMALUSER safer level leaves it, at medium
/// integrity. Unlike a restricted token with Administrators denied, a child
/// with it starts on a service's desktop.
fn standard_token() -> OwnedHandle {
    let mut level: SAFER_LEVEL_HANDLE = null_mut();
    let mut token: HANDLE = null_mut();
    // S-1-16-8192: medium mandatory level.
    let mut medium = SID {
        Revision: 1,
        SubAuthorityCount: 1,
        IdentifierAuthority: SID_IDENTIFIER_AUTHORITY {
            Value: [0, 0, 0, 0, 0, 16],
        },
        SubAuthority: [0x2000],
    };
    let label = TOKEN_MANDATORY_LABEL {
        Label: SID_AND_ATTRIBUTES {
            Sid: (&raw mut medium).cast(),
            Attributes: 0x20, // SE_GROUP_INTEGRITY
        },
    };
    // SAFETY: out-params of the documented calls, each checked; the level is
    // closed once and the token is owned from here. The label and its SID are
    // live for the call.
    unsafe {
        let error = || std::io::Error::last_os_error();
        let (scope, id) = (SAFER_SCOPEID_USER, SAFER_LEVELID_NORMALUSER);
        let ok = SaferCreateLevel(scope, id, SAFER_LEVEL_OPEN, &mut level, null_mut());
        assert_ne!(ok, 0, "{}", error());
        let ok = SaferComputeTokenFromLevel(level, null_mut(), &mut token, 0, null_mut());
        assert_ne!(ok, 0, "{}", error());
        SaferCloseLevel(level);
        let size = (size_of_val(&label) + size_of_val(&medium)) as u32;
        let ok = SetTokenInformation(token, TokenIntegrityLevel, (&raw const label).cast(), size);
        assert_ne!(ok, 0, "{}", error());
        OwnedHandle::from_raw_handle(token)
    }
}
