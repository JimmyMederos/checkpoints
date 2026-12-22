//! `ws run` on Windows: the command, and every process it starts, in a job
//! object that the runner holds and is not a member of (DESIGN §6). Part of
//! the Windows backend, under its scoped `allow(unsafe_code)`.
//!
//! - The job is unnamed and its handle is not inheritable, so the runner
//!   holds the only handle. `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`: when the
//!   runner ends, however it ends, the kernel closes that handle and kills
//!   every process still in the job. No `BREAKAWAY_OK`: a member that asks to
//!   leave (`CREATE_BREAKAWAY_FROM_JOB`) is refused.
//! - The command is created in the job (`PROC_THREAD_ATTRIBUTE_JOB_LIST`),
//!   from its first instruction; the runner stays outside, so it can wait for
//!   the job to empty without waiting for itself.
//! - It inherits exactly the runner's standard handles
//!   (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`), nothing else of the runner's.

use std::collections::HashMap;
use std::ffi::{c_void, OsStr};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    DuplicateHandle, BOOL, DUPLICATE_SAME_ACCESS, FALSE, HANDLE, INVALID_HANDLE_VALUE, TRUE,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Console::{
    GetStdHandle, SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT, STD_ERROR_HANDLE,
    STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JobObjectBasicAccountingInformation, JobObjectBasicProcessIdList,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess, GetExitCodeProcess,
    InitializeProcThreadAttributeList, UpdateProcThreadAttribute, WaitForSingleObject,
    EXTENDED_STARTUPINFO_PRESENT, INFINITE, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_JOB_LIST, STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

use super::process::{process_probe, ProcessProbe};

/// A command running in a job of its own.
#[derive(Debug)]
pub struct JobChild {
    // Field order is drop order: the process handle first, then the job,
    // whose close kills what is still in it.
    process: OwnedHandle,
    job: OwnedHandle,
    pid: u32,
}

/// Start `program` (a full path to an `.exe` or `.com`) with `args` in `cwd`,
/// in a new job that kills its processes when its last handle closes.
pub fn spawn_in_job(program: &Path, args: &[&OsStr], cwd: &Path) -> io::Result<JobChild> {
    let application = wide(program.as_os_str())?;
    let directory = wide(cwd.as_os_str())?;
    let mut line = command_line(program.as_os_str(), args)?;
    // SAFETY: every pointer passed below is to a local that outlives the call
    // it is passed to: the job and the duplicated handles are owned here
    // (`OwnedHandle`), the attribute list's storage is `list` and lives until
    // `DeleteProcThreadAttributeList`, and the values the list points at
    // (`job_raw`, `inherit_raw`) live until `CreateProcessW` returns. The
    // structures are zeroed plain data with their size fields set.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(job);
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        // The standard handles, duplicated as inheritable: the only handles
        // the command gets.
        let me = GetCurrentProcess();
        let mut inherit: Vec<OwnedHandle> = Vec::new();
        let mut std_handles: [HANDLE; 3] = [std::ptr::null_mut(); 3];
        for (slot, which) in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]
            .into_iter()
            .enumerate()
        {
            let handle = GetStdHandle(which);
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                continue;
            }
            let mut copy: HANDLE = std::ptr::null_mut();
            if DuplicateHandle(me, handle, me, &mut copy, 0, TRUE, DUPLICATE_SAME_ACCESS) == 0 {
                return Err(io::Error::last_os_error());
            }
            std_handles[slot] = copy;
            inherit.push(OwnedHandle::from_raw_handle(copy));
        }
        let attributes = if inherit.is_empty() { 1 } else { 2 };
        let mut size = 0usize;
        // The first call only measures (it fails with "insufficient buffer").
        InitializeProcThreadAttributeList(std::ptr::null_mut(), attributes, 0, &mut size);
        let mut list = vec![0u64; size.div_ceil(8).max(1)];
        let attribute_list = list.as_mut_ptr().cast::<c_void>();
        if InitializeProcThreadAttributeList(attribute_list, attributes, 0, &mut size) == 0 {
            return Err(io::Error::last_os_error());
        }
        let job_raw: HANDLE = job.as_raw_handle();
        let inherit_raw: Vec<HANDLE> = inherit.iter().map(AsRawHandle::as_raw_handle).collect();
        let mut failed = UpdateProcThreadAttribute(
            attribute_list,
            0,
            PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
            std::ptr::from_ref(&job_raw).cast(),
            size_of::<HANDLE>(),
            std::ptr::null_mut(),
            std::ptr::null(),
        ) == 0;
        if !failed && !inherit_raw.is_empty() {
            failed = UpdateProcThreadAttribute(
                attribute_list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                inherit_raw.as_ptr().cast(),
                inherit_raw.len() * size_of::<HANDLE>(),
                std::ptr::null_mut(),
                std::ptr::null(),
            ) == 0;
        }
        if failed {
            let error = io::Error::last_os_error();
            DeleteProcThreadAttributeList(attribute_list);
            return Err(error);
        }
        let mut startup: STARTUPINFOEXW = std::mem::zeroed();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.lpAttributeList = attribute_list;
        if !inherit.is_empty() {
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup.StartupInfo.hStdInput = std_handles[0];
            startup.StartupInfo.hStdOutput = std_handles[1];
            startup.StartupInfo.hStdError = std_handles[2];
        }
        let mut info: PROCESS_INFORMATION = std::mem::zeroed();
        let created = CreateProcessW(
            application.as_ptr(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            if inherit.is_empty() { FALSE } else { TRUE },
            EXTENDED_STARTUPINFO_PRESENT,
            std::ptr::null(),
            directory.as_ptr(),
            &startup.StartupInfo,
            &mut info,
        );
        let error = io::Error::last_os_error();
        DeleteProcThreadAttributeList(attribute_list);
        drop(list);
        drop(inherit);
        if created == 0 {
            return Err(error);
        }
        drop(OwnedHandle::from_raw_handle(info.hThread));
        Ok(JobChild {
            process: OwnedHandle::from_raw_handle(info.hProcess),
            job,
            pid: info.dwProcessId,
        })
    }
}

impl JobChild {
    /// The command's process id.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Wait up to `timeout` (for ever with `None`) for the command itself to
    /// exit: `Some(exit code)`, or `None` while it runs.
    pub fn wait(&self, timeout: Option<Duration>) -> io::Result<Option<u32>> {
        // A timeout, however long, never becomes INFINITE (u32::MAX).
        let millis = timeout.map_or(INFINITE, |t| {
            u32::try_from(t.as_millis().min(u128::from(INFINITE - 1))).unwrap_or(INFINITE - 1)
        });
        // SAFETY: a wait on, and a query of, the process handle this owns.
        unsafe {
            match WaitForSingleObject(self.process.as_raw_handle(), millis) {
                WAIT_OBJECT_0 => {
                    let mut code = 0u32;
                    if GetExitCodeProcess(self.process.as_raw_handle(), &mut code) == 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(Some(code))
                }
                WAIT_TIMEOUT => Ok(None),
                _ => Err(io::Error::last_os_error()),
            }
        }
    }

    /// How many processes are in the job now, as Windows counts them. One that
    /// has exited can still be counted for a moment, the command too; `0`
    /// therefore says that the job is empty, and any other number says only
    /// that it may not be. [`Self::running`] says what runs.
    pub fn active_processes(&self) -> io::Result<u32> {
        // SAFETY: a counted query into a zeroed local of the size passed.
        unsafe {
            let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
            if QueryInformationJobObject(
                self.job.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                std::ptr::from_mut(&mut info).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(info.ActiveProcesses)
        }
    }

    /// The processes of the job that have not exited. The job can list one
    /// that has: the command, when a wait for it has just returned.
    ///
    /// Each one listed is asked, whatever it is, and left out only when
    /// Windows says that it has exited or that there is no such process; one
    /// that cannot be asked is kept. The command's id cannot have become
    /// another process's, because this holds its handle. Another member's can,
    /// between the list and the question: the member is gone then, and the
    /// answer is about a process that is not in the job. At worst it is kept.
    pub fn running(&self) -> io::Result<Vec<u32>> {
        let mut pids = self.process_ids()?;
        pids.retain(|&pid| process_probe(pid) != ProcessProbe::Absent);
        Ok(pids)
    }

    /// The ids the job lists now.
    fn process_ids(&self) -> io::Result<Vec<u32>> {
        // JOBOBJECT_BASIC_PROCESS_ID_LIST: two u32 counts in the first usize
        // (64-bit Windows), then one usize per id.
        const _: () = assert!(size_of::<usize>() == 8);
        /// More than any job of a `ws run` holds; the list is not grown past it.
        const MOST: usize = 1 << 16;
        let mut room = 64usize;
        loop {
            let mut buffer = vec![0usize; 1 + room];
            let bytes = u32::try_from(buffer.len() * size_of::<usize>())
                .map_err(|_| io::Error::other("the job lists too many processes"))?;
            // SAFETY: a counted query into `buffer`, whose byte size is passed.
            let got = unsafe {
                QueryInformationJobObject(
                    self.job.as_raw_handle(),
                    JobObjectBasicProcessIdList,
                    buffer.as_mut_ptr().cast(),
                    bytes,
                    std::ptr::null_mut(),
                )
            };
            let error = io::Error::last_os_error();
            let assigned = buffer[0] as u64 & 0xFFFF_FFFF;
            let listed = (buffer[0] as u64 >> 32) as usize;
            if got != 0 && listed as u64 >= assigned {
                return Ok(buffer[1..1 + listed.min(room)]
                    .iter()
                    .map(|&pid| pid as u32)
                    .collect());
            }
            // ERROR_MORE_DATA (234): grow and ask again.
            if got == 0 && error.raw_os_error() != Some(234) {
                return Err(error);
            }
            let wanted = usize::try_from(assigned)
                .unwrap_or(usize::MAX)
                .saturating_add(16)
                .max(room * 2);
            if room >= MOST || wanted > MOST {
                return Err(io::Error::other("the job lists too many processes"));
            }
            room = wanted;
        }
    }

    /// End every process in the job, with `exit_code`.
    pub fn terminate(&self, exit_code: u32) -> io::Result<()> {
        // SAFETY: a call on the job handle this owns.
        if unsafe { TerminateJobObject(self.job.as_raw_handle(), exit_code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// The program names of `pids` (from one process snapshot); a pid that is
/// gone or unnamed is left out.
pub fn process_names(pids: &[u32]) -> HashMap<u32, String> {
    super::holders::process_names(pids)
}

/// Console Ctrl-C and Ctrl-Break seen since [`hold_console_events`].
static INTERRUPTS: AtomicU64 = AtomicU64::new(0);

/// A console event, as [`hold_console_events`] hands it on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleEvent {
    /// Ctrl-C or Ctrl-Break.
    Interrupt,
    /// The console is closing, the user logging off or Windows shutting
    /// down: this process is ended once the handler returns.
    Close,
}

/// What [`hold_console_events`] calls; for [`ConsoleEvent::Interrupt`] it
/// returns whether this process goes on (`true`) or is ended as it would
/// have been without a handler (`false`).
pub type OnConsoleEvent = Arc<dyn Fn(ConsoleEvent) -> bool + Send + Sync>;

static ON_EVENT: Mutex<Option<OnConsoleEvent>> = Mutex::new(None);
static HELD: AtomicBool = AtomicBool::new(false);

/// While held, console events go to `on_event` (called on the thread
/// Windows starts for them). The handler is a function, not `NULL`, so a
/// command started meanwhile does not inherit an "ignore Ctrl-C" flag.
/// Dropping the guard unregisters it and drops `on_event`. One at a time:
/// a second hold is refused.
pub fn hold_console_events(on_event: OnConsoleEvent) -> io::Result<ConsoleEvents> {
    if HELD.swap(true, Ordering::SeqCst) {
        return Err(io::Error::other("console events are already held"));
    }
    *ON_EVENT.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(on_event);
    // SAFETY: registers a handler with the signature the API requires.
    if unsafe { SetConsoleCtrlHandler(Some(console_event), TRUE) } == 0 {
        let error = io::Error::last_os_error();
        *ON_EVENT.lock().unwrap_or_else(|poison| poison.into_inner()) = None;
        HELD.store(false, Ordering::SeqCst);
        return Err(error);
    }
    Ok(ConsoleEvents { _held: () })
}

/// The console events held: [`hold_console_events`].
#[derive(Debug)]
#[must_use = "console events go back to Windows' default when this is dropped"]
pub struct ConsoleEvents {
    _held: (),
}

impl Drop for ConsoleEvents {
    fn drop(&mut self) {
        // SAFETY: unregisters the handler `hold_console_events` registered.
        unsafe { SetConsoleCtrlHandler(Some(console_event), FALSE) };
        *ON_EVENT.lock().unwrap_or_else(|poison| poison.into_inner()) = None;
        HELD.store(false, Ordering::SeqCst);
    }
}

/// How many Ctrl-C and Ctrl-Break this process was sent so far.
pub fn console_interrupts() -> u64 {
    INTERRUPTS.load(Ordering::SeqCst)
}

extern "system" fn console_event(kind: u32) -> BOOL {
    let on_event = ON_EVENT
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    let Some(on_event) = on_event else {
        return FALSE;
    };
    // No panic may cross this boundary.
    if kind == CTRL_C_EVENT || kind == CTRL_BREAK_EVENT {
        INTERRUPTS.fetch_add(1, Ordering::SeqCst);
        let goes_on =
            std::panic::catch_unwind(AssertUnwindSafe(|| on_event(ConsoleEvent::Interrupt)));
        return if goes_on.unwrap_or(false) {
            TRUE
        } else {
            FALSE
        };
    }
    let _ = std::panic::catch_unwind(AssertUnwindSafe(|| on_event(ConsoleEvent::Close)));
    FALSE
}

/// `text` as UTF-16 with a terminating NUL; an interior NUL is refused.
fn wide(text: &OsStr) -> io::Result<Vec<u16>> {
    let mut units: Vec<u16> = text.encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a NUL character in a command, an argument or a folder",
        ));
    }
    units.push(0);
    Ok(units)
}

/// The command line the C runtime (and Rust's `std::env::args`) splits back
/// into `program` and `args` exactly: each part quoted when it is empty or
/// holds a space, a tab or a quote, with backslashes doubled before a quote.
/// Not for `cmd.exe`, whose rules differ (`.bat` and `.cmd` are refused).
pub fn command_line(program: &OsStr, args: &[&OsStr]) -> io::Result<Vec<u16>> {
    let mut line = Vec::new();
    for (at, part) in std::iter::once(program)
        .chain(args.iter().copied())
        .enumerate()
    {
        if at > 0 {
            line.push(u16::from(b' '));
        }
        append_quoted(&mut line, part);
    }
    if line.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a NUL character in the command or its arguments",
        ));
    }
    line.push(0);
    Ok(line)
}

fn append_quoted(line: &mut Vec<u16>, part: &OsStr) {
    let units: Vec<u16> = part.encode_wide().collect();
    let plain = !units.is_empty()
        && !units
            .iter()
            .any(|&u| u == u16::from(b' ') || u == u16::from(b'\t') || u == u16::from(b'"'));
    if plain {
        line.extend_from_slice(&units);
        return;
    }
    line.push(u16::from(b'"'));
    let mut backslashes = 0usize;
    for &unit in &units {
        if unit == u16::from(b'\\') {
            backslashes += 1;
            continue;
        }
        if unit == u16::from(b'"') {
            // Each backslash before a quote doubled, and the quote escaped.
            line.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes * 2 + 1));
        } else {
            line.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes));
        }
        backslashes = 0;
        line.push(unit);
    }
    // Backslashes before the closing quote doubled.
    line.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes * 2));
    line.push(u16::from(b'"'));
}
