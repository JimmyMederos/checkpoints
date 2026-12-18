//! Windows process liveness probe for the store lock and `ws run` sessions
//! (`OpenProcess` + `WaitForSingleObject` + `GetProcessTimes`). Part of the
//! Windows backend, under its scoped `allow(unsafe_code)`.

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, FILETIME,
    STILL_ACTIVE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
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

/// Probe process `pid` with `OpenProcess`, a zero-length wait on it and
/// `GetProcessTimes`: no child process, no shell, no locale.
/// `ERROR_INVALID_PARAMETER` from `OpenProcess` is the documented "no such
/// pid"; every other failure is [`ProcessProbe::Unknown`].
///
/// Exited is what the wait says (the process object is signalled), not an
/// exit code: a process that exited with 259 (`STILL_ACTIVE`) is not alive.
/// Where the right to wait is denied, the exit code is all there is to go
/// by, and 259 reads as alive (never as gone).
pub fn process_probe(pid: u32) -> ProcessProbe {
    // SAFETY: plain Win32 calls on a handle this function opens and closes;
    // every out-pointer is a local, initialised, correctly sized value.
    unsafe {
        let mut handle = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        );
        let mut can_wait = true;
        if handle.is_null() && GetLastError() == ERROR_ACCESS_DENIED {
            can_wait = false;
            handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        }
        if handle.is_null() {
            return if GetLastError() == ERROR_INVALID_PARAMETER {
                ProcessProbe::Absent
            } else {
                ProcessProbe::Unknown
            };
        }
        // A handle can outlive its process; an exited one is not "alive".
        let exited = if can_wait {
            match WaitForSingleObject(handle, 0) {
                WAIT_OBJECT_0 => Some(true),
                WAIT_TIMEOUT => Some(false),
                _ => None,
            }
        } else {
            let mut exit: u32 = 0;
            (GetExitCodeProcess(handle, &mut exit) != 0).then_some(exit != STILL_ACTIVE as u32)
        };
        match exited {
            None => {
                CloseHandle(handle);
                return ProcessProbe::Unknown;
            }
            Some(true) => {
                CloseHandle(handle);
                return ProcessProbe::Absent;
            }
            Some(false) => {}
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

/// The Windows installation GUID, used to establish lock-owner locality.
pub fn windows_machine_guid() -> Option<String> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY,
    };

    let key: Vec<u16> = r"SOFTWARE\Microsoft\Cryptography"
        .encode_utf16()
        .chain([0])
        .collect();
    let value: Vec<u16> = "MachineGuid".encode_utf16().chain([0]).collect();
    let mut data = [0u16; 64];
    let mut size = std::mem::size_of_val(&data) as u32;
    // SAFETY: key and value are NUL-terminated UTF-16. The output buffer
    // holds size bytes, and the registry type output is optional.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
            std::ptr::null_mut(),
            data.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let end = data.iter().position(|unit| *unit == 0)?;
    let guid = String::from_utf16(&data[..end]).ok()?.to_ascii_lowercase();
    (guid.split('-').map(str::len).eq([8, 4, 4, 4, 12])
        && guid
            .bytes()
            .all(|byte| byte == b'-' || byte.is_ascii_hexdigit())
        && guid.bytes().any(|byte| byte != b'0' && byte != b'-'))
    .then_some(guid)
}

/// Milliseconds elapsed since Windows started, including time spent asleep.
pub fn windows_uptime_ms() -> u64 {
    // SAFETY: GetTickCount64 takes no arguments and reads the system timer.
    unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() }
}

/// FILETIME ticks (100 ns) between 1601-01-01 and 1970-01-01.
pub(super) const UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;

/// When this boot started, as the kernel keeps it
/// (`SystemTimeOfDayInformation.BootTime`): FILETIME ticks, 100 ns since
/// 1601 UTC. Read, not derived: `now - uptime` moves by the timer's
/// granularity and the time between its two reads, so two processes of one
/// boot could disagree; this answers them alike. It is not fixed for the
/// boot: setting the wall clock adds the step to it (`KeSetSystemTime` adds
/// it to `KeBootTime` and to `BootTimeBias`), so a reading from before a
/// clock change differs from one after by the step. `None` when the query
/// fails or answers nothing plausible.
pub fn windows_boot_time() -> Option<i64> {
    use windows_sys::Wdk::System::SystemInformation::{
        NtQuerySystemInformation, SystemTimeOfDayInformation,
    };
    // SYSTEM_TIMEOFDAY_INFORMATION: BootTime, CurrentTime (i64 each),
    // TimeZoneBias (i64), TimeZoneId, Reserved (u32 each), BootTimeBias,
    // SleepTimeBias (u64 each): 48 bytes.
    let mut info = [0i64; 6];
    let mut written = 0u32;
    // SAFETY: `info` is a live, aligned 48-byte out-buffer of the size passed.
    let status = unsafe {
        NtQuerySystemInformation(
            SystemTimeOfDayInformation,
            info.as_mut_ptr().cast(),
            std::mem::size_of_val(&info) as u32,
            &mut written,
        )
    };
    let (boot, now) = (info[0], info[1]);
    (status >= 0 && written >= 16 && boot > UNIX_EPOCH_TICKS && boot <= now).then_some(boot)
}

/// This boot, in a form that a change of the wall clock does not move:
/// `BootTime - BootTimeBias` from `SystemTimeOfDayInformation`, FILETIME
/// ticks. Setting the clock adds the step to both (`KeSetSystemTime`), so the
/// difference stays the time the boot began by the clock of then (DESIGN §13,
/// the boot-id correction). `None` when the query fails or is shorter than
/// the field. Not measured with a clock that was set: changing it is a system
/// setting; the bias was 0 on the box. A wrong guess here can only make two
/// readings of one boot differ, which reads as cannot-tell, never as ended.
pub fn windows_boot_id() -> Option<i64> {
    use windows_sys::Wdk::System::SystemInformation::{
        NtQuerySystemInformation, SystemTimeOfDayInformation,
    };
    let mut info = [0i64; 6];
    let mut written = 0u32;
    // SAFETY: `info` is a live, aligned 48-byte out-buffer of the size passed.
    let status = unsafe {
        NtQuerySystemInformation(
            SystemTimeOfDayInformation,
            info.as_mut_ptr().cast(),
            std::mem::size_of_val(&info) as u32,
            &mut written,
        )
    };
    // BootTime [0], CurrentTime [1], TimeZoneBias [2], TimeZoneId and
    // Reserved [3], BootTimeBias [4] (a u64), SleepTimeBias [5].
    let (boot, now, bias) = (info[0], info[1], info[4]);
    let id = boot.checked_sub(bias)?;
    (status >= 0 && written >= 40 && boot > UNIX_EPOCH_TICKS && boot <= now && id > 0).then_some(id)
}

/// [`windows_boot_time`] in milliseconds since the Unix epoch.
pub fn windows_boot_time_ms() -> Option<i64> {
    windows_boot_time().map(|ticks| (ticks - UNIX_EPOCH_TICKS) / 10_000)
}
