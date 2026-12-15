//! Real child processes that hold a tree (Windows), for the holder scan's
//! tests. A child is this test binary again, running only its `holder_child`
//! test with `hold=` and `path=` among its arguments: libtest takes those for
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
    ReadDirectoryChangesW, FILE_FLAG_OVERLAPPED, FILE_NOTIFY_CHANGE_FILE_NAME,
};
use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, FILE_MAP_READ, FILE_MAP_WRITE, PAGE_READONLY, PAGE_READWRITE,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessAsUserW, WaitForSingleObject, CREATE_NO_WINDOW, PROCESS_INFORMATION,
    STARTF_USESTDHANDLES, STARTUPINFOW,
};

pub const GENERIC_READ: u32 = 0x8000_0000;
pub const READ_WRITE: u32 = 0xC000_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const READY: &str = "HOLDER-SAYS ";

/// What a child does with the path it is given.
#[derive(Debug, Clone, Copy)]
pub enum Hold {
    /// Makes it its working directory.
    Cwd,
    /// Opens it (a file, a directory or a stream): access, share mode.
    Open(u32, u32),
    /// Waits for changes in it.
    Watch,
    /// Maps it and closes the file and mapping handles.
    View { writable: bool },
    /// Loads it as a DLL.
    Load,
    /// Runs, and does nothing: the path is the program itself.
    Run,
    /// Scans the tree there and says what it found.
    Scan,
}

impl Hold {
    fn spell(self) -> String {
        match self {
            Hold::Cwd => "cwd".into(),
            Hold::Open(access, share) => format!("open:{access}:{share}"),
            Hold::Watch => "watch".into(),
            Hold::View { writable } => format!("view:{writable}"),
            Hold::Load => "load".into(),
            Hold::Run => "run".into(),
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
            "watch" => Hold::Watch,
            "view" => Hold::View {
                writable: text.ends_with("true"),
            },
            "load" => Hold::Load,
            "run" => Hold::Run,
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

    /// [`Holder::new`], running `program` (a copy of this one).
    pub fn from_program(program: &Path, hold: Hold, path: &Path) -> Holder {
        use std::process::{Command, Stdio};
        let mut child = Command::new(program)
            .args(arguments(hold, path))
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
        line.extend(arguments(hold, path).map(|argument| format!("\"{argument}\"")));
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

fn arguments(hold: Hold, path: &Path) -> impl Iterator<Item = String> {
    // `holder_child` stands next to this module in the binary that includes
    // it; libtest names a test without the crate.
    let here = module_path!();
    let (_, beside) = here.split_once("::").unwrap();
    let test = match beside.rsplit_once("::") {
        Some((module, _)) => format!("{module}::holder_child"),
        None => "holder_child".to_string(),
    };
    [
        test,
        "--exact".into(),
        "--nocapture".into(),
        "--test-threads=1".into(),
        format!("hold={}", hold.spell()),
        format!("path={}", path.display()),
    ]
    .into_iter()
}

/// The child's side. Does nothing in a normal run of the tests.
pub fn child(scan: impl Fn(&Path) -> String) {
    let argument = |key: &str| std::env::args().find_map(|a| a.strip_prefix(key).map(String::from));
    let (Some(hold), Some(path)) = (argument("hold="), argument("path=")) else {
        return;
    };
    let path = Path::new(&path);
    let mut said = "holding".to_string();
    let mut held: Vec<File> = Vec::new();
    match Hold::read(&hold) {
        Hold::Cwd => std::env::set_current_dir(path).unwrap(),
        Hold::Open(access, share) => held.push(
            OpenOptions::new()
                .access_mode(access)
                .share_mode(share)
                .custom_flags(BACKUP_SEMANTICS)
                .open(path)
                .unwrap(),
        ),
        Hold::Watch => held.push(watch(path)),
        Hold::View { writable } => map(path, writable),
        Hold::Load => load(path),
        Hold::Run => {}
        Hold::Scan => said = scan(path),
    }
    println!("{READY}{said}");
    std::io::stdout().flush().unwrap();
    // The parent lets go of the pipe, or is gone.
    let _ = std::io::stdin().read_to_end(&mut Vec::new());
    drop(held);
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
    let directory = OpenOptions::new()
        .access_mode(1) // FILE_LIST_DIRECTORY
        .share_mode(7)
        .custom_flags(BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED)
        .open(path)
        .unwrap();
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
