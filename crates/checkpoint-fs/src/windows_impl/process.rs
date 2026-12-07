//! Windows process liveness probe for the store lock (`OpenProcess` +
//! `GetExitCodeProcess` + `GetProcessTimes`). Part of the Windows backend,
//! under its scoped `allow(unsafe_code)`.

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_INVALID_PARAMETER, FILETIME, STILL_ACTIVE,
};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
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
