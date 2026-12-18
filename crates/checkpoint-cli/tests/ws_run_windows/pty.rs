//! A pseudo console (ConPTY) for ckpt to run in, held by the test.
//!
//! Closing it sends each process attached a real `CTRL_CLOSE_EVENT`, as a
//! terminal window closed does, and it needs no window to close: on GitHub's
//! hosted Windows runner a `WM_CLOSE` posted to a console's own window was
//! taken (`PostMessageW` succeeded) and never closed the console.

use std::collections::BTreeMap;
use std::ffi::{c_void, OsStr, OsString};
use std::io::{PipeWriter, Read};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{channel, Receiver};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Console::{ClosePseudoConsole, CreatePseudoConsole, COORD, HPCON};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    InitializeProcThreadAttributeList, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject, CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT,
    PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTUPINFOEXW,
};

use super::LIMIT;

/// A process started in a pseudo console of its own, and what the console
/// showed (escape sequences and all).
pub struct Pty {
    console: HPCON,
    process: HANDLE,
    input: Option<PipeWriter>,
    shown: Receiver<Vec<u8>>,
}

impl Pty {
    /// Start `command` (its program, arguments, folder and environment) in
    /// a new pseudo console. Nothing is inherited: its standard handles are
    /// the console's.
    pub fn start(command: &Command) -> Pty {
        let (input_read, input) = std::io::pipe().unwrap();
        let (mut output, output_write) = std::io::pipe().unwrap();
        let args: Vec<&OsStr> = command.get_args().collect();
        let mut line =
            checkpoint_fs::windows_job::command_line(command.get_program(), &args).unwrap();
        let environment = environment(command);
        let folder: Vec<u16> = command
            .get_current_dir()
            .expect("a folder to run in")
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        let mut console: HPCON = 0;
        let mut size = 0usize;
        // SAFETY: the pipe handles are open for the call (the console takes
        // copies); the attribute list lives in `list`, sized as the first
        // call asked, until it is deleted after CreateProcessW; the
        // pseudo-console attribute takes the HPCON itself as its value;
        // `line`, `environment` (a sorted, doubly terminated UTF-16 block)
        // and `folder` are terminated and outlive the call; the thread
        // handle is closed at once and the process handle is the Pty's.
        let process = unsafe {
            let made = CreatePseudoConsole(
                COORD { X: 400, Y: 50 },
                input_read.as_raw_handle(),
                output_write.as_raw_handle(),
                0,
                &mut console,
            );
            assert_eq!(made, 0, "CreatePseudoConsole: {made:#x}");
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size);
            let mut list = vec![0u64; size.div_ceil(8)];
            let attributes = list.as_mut_ptr().cast::<c_void>();
            let ready = InitializeProcThreadAttributeList(attributes, 1, 0, &mut size) != 0
                && UpdateProcThreadAttribute(
                    attributes,
                    0,
                    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                    console as *const c_void,
                    std::mem::size_of::<HPCON>(),
                    null_mut(),
                    null(),
                ) != 0;
            assert!(ready, "{}", std::io::Error::last_os_error());
            let mut info: STARTUPINFOEXW = std::mem::zeroed();
            info.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
            info.lpAttributeList = attributes;
            let mut started: PROCESS_INFORMATION = std::mem::zeroed();
            let done = CreateProcessW(
                null(),
                line.as_mut_ptr(),
                null(),
                null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                environment.as_ptr().cast(),
                folder.as_ptr(),
                &info.StartupInfo,
                &mut started,
            );
            let error = std::io::Error::last_os_error();
            DeleteProcThreadAttributeList(attributes);
            if done == 0 {
                ClosePseudoConsole(console);
                panic!("CreateProcessW: {error}");
            }
            CloseHandle(started.hThread);
            started.hProcess
        };
        drop(input_read);
        drop(output_write);
        // Read all the console shows: a console whose output nobody reads
        // stops, and closing it waits for its output to be read.
        let (send, shown) = channel();
        std::thread::spawn(move || {
            let mut all = Vec::new();
            let _ = output.read_to_end(&mut all);
            let _ = send.send(all);
        });
        Pty {
            console,
            process,
            input: Some(input),
            shown,
        }
    }

    /// Close the console, as a terminal window is closed, and wait for the
    /// process to exit: its exit code, and what the console showed.
    pub fn close(mut self) -> (u32, String) {
        let console = std::mem::take(&mut self.console);
        let limit = u32::try_from(LIMIT.as_millis()).unwrap();
        // SAFETY: `console` is this Pty's, taken from it so it is closed
        // once; the process handle is open until the Pty is dropped.
        let (waited, code) = unsafe {
            // It may wait for the console's processes: the test waits for
            // ckpt instead, within its limit.
            std::thread::spawn(move || ClosePseudoConsole(console));
            let waited = WaitForSingleObject(self.process, limit);
            let mut code = 0u32;
            GetExitCodeProcess(self.process, &mut code);
            (waited, code)
        };
        self.input.take();
        let shown = self
            .shown
            .recv_timeout(LIMIT)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_else(|_| "(the console's output never ended)".to_string());
        assert_eq!(
            waited, WAIT_OBJECT_0,
            "ckpt did not exit within {LIMIT:?} of the close: {shown}"
        );
        (code, shown)
    }
}

impl Drop for Pty {
    /// The process never outlives the test.
    fn drop(&mut self) {
        // SAFETY: the handle is this Pty's; ending a process that already
        // exited fails harmlessly; the console, unless `close` took it, is
        // this Pty's and closed once.
        unsafe {
            TerminateProcess(self.process, 1);
            if self.console != 0 {
                ClosePseudoConsole(self.console);
            }
            CloseHandle(self.process);
        }
    }
}

/// This process's environment with `command`'s changes, as the block
/// CreateProcessW takes: `NAME=value` strings sorted by name, case ignored.
fn environment(command: &Command) -> Vec<u16> {
    let key = |name: &OsStr| name.to_string_lossy().to_uppercase();
    let mut vars: BTreeMap<String, (OsString, OsString)> = std::env::vars_os()
        .map(|(name, value)| (key(&name), (name, value)))
        .collect();
    for (name, value) in command.get_envs() {
        match value {
            Some(value) => vars.insert(key(name), (name.to_owned(), value.to_owned())),
            None => vars.remove(&key(name)),
        };
    }
    let mut block = Vec::new();
    for (name, value) in vars.values() {
        block.extend(name.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}
