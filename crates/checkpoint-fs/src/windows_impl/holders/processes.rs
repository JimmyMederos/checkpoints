//! The processes that run: their names, sessions, creation times and
//! accounts. Only to name a holder; no pid is judged, or dropped, by what is
//! missing here.

use std::collections::HashMap;
use std::io;
use std::mem::offset_of;
use std::ptr;
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Wdk::System::SystemInformation::{
    NtQuerySystemInformation, SystemProcessInformation,
};
use windows_sys::Win32::Foundation::{
    STATUS_BUFFER_OVERFLOW, STATUS_BUFFER_TOO_SMALL, STATUS_INFO_LENGTH_MISMATCH, UNICODE_STRING,
};
use windows_sys::Win32::System::RemoteDesktop::{
    WTSEnumerateProcessesExW, WTSFreeMemoryExW, WTSTypeProcessInfoLevel1,
    WTS_CURRENT_SERVER_HANDLE, WTS_PROCESS_INFO_EXW,
};
use windows_sys::Win32::System::WindowsProgramming::SYSTEM_PROCESS_INFORMATION;

use super::super::acl::sid_from;
use super::super::nt_err;
use super::super::process::UNIX_EPOCH_TICKS;
use super::malformed;

/// `WTS_ANY_SESSION`.
const ANY_SESSION: u32 = 0xFFFF_FFFE;

/// A process as the snapshot has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Process {
    /// The program's file name; the idle process has none.
    pub name: Option<String>,
    pub session: u32,
    /// FILETIME ticks.
    pub created: i64,
    /// The account's SID, when Windows says: a standard user is told only
    /// about their own processes.
    pub account: Option<String>,
}

/// Now, in FILETIME ticks.
pub(super) fn now() -> i64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since.as_nanos() / 100)
        .unwrap_or(i64::MAX)
        .saturating_add(UNIX_EPOCH_TICKS)
}

/// Every process, by pid. `SystemProcessInformation` covers protected and
/// other accounts' processes alike, for any caller.
pub(super) fn snapshot() -> io::Result<HashMap<u32, Process>> {
    let mut room = 1usize << 20;
    for _ in 0..10 {
        // u64 storage aligns the records.
        let mut buffer = vec![0u64; room / 8];
        let mut written = 0u32;
        // Safety: `buffer` is a live allocation of the size passed.
        let status = unsafe {
            NtQuerySystemInformation(
                SystemProcessInformation,
                buffer.as_mut_ptr().cast(),
                (buffer.len() * 8) as u32,
                &mut written,
            )
        };
        if matches!(
            status,
            STATUS_INFO_LENGTH_MISMATCH | STATUS_BUFFER_OVERFLOW | STATUS_BUFFER_TOO_SMALL
        ) {
            room = (written as usize).max(room).saturating_mul(2).min(1 << 30);
            continue;
        }
        if status < 0 {
            return Err(nt_err(status));
        }
        let filled = buffer.iter().take((written as usize).div_ceil(8));
        let bytes: Vec<u8> = filled.flat_map(|word| word.to_le_bytes()).collect();
        let mut running = bytes
            .get(..written as usize)
            .and_then(|bytes| parse(bytes, buffer.as_ptr().addr()))
            .ok_or_else(|| malformed("list of running processes"))?;
        add_accounts(&mut running);
        return Ok(running);
    }
    Err(io::Error::other(
        "the list of running processes kept growing",
    ))
}

/// The records in `bytes`, whose names are pointers into the buffer that was
/// at `base` when the kernel filled it. `None` when a record or a name lies
/// outside it, or a name is not whole UTF-16 units.
pub(super) fn parse(bytes: &[u8], base: usize) -> Option<HashMap<u32, Process>> {
    const WORD: usize = size_of::<usize>();
    // Reserved1 begins at 8; CreateTime is 24 bytes into it.
    const CREATED: usize = offset_of!(SYSTEM_PROCESS_INFORMATION, Reserved1) + 24;
    const NAME: usize = offset_of!(SYSTEM_PROCESS_INFORMATION, ImageName);
    let mut out = HashMap::new();
    let mut at = 0usize;
    loop {
        let field = |offset: usize, len: usize| {
            let start = at.checked_add(offset)?;
            bytes.get(start..start.checked_add(len)?)
        };
        let u32_at = |offset| Some(u32::from_le_bytes(field(offset, 4)?.try_into().ok()?));
        let word_at = |offset| Some(usize::from_le_bytes(field(offset, WORD)?.try_into().ok()?));
        let next = u32_at(offset_of!(SYSTEM_PROCESS_INFORMATION, NextEntryOffset))? as usize;
        let len_at = NAME + offset_of!(UNICODE_STRING, Length);
        let len = u16::from_le_bytes(field(len_at, 2)?.try_into().ok()?) as usize;
        if !len.is_multiple_of(2) {
            return None;
        }
        let name = match word_at(NAME + offset_of!(UNICODE_STRING, Buffer))? {
            0 => None,
            pointer => {
                let start = pointer.checked_sub(base)?;
                let units: Vec<u16> = bytes
                    .get(start..start.checked_add(len)?)?
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| u16::from_le_bytes(*pair))
                    .collect();
                (!units.is_empty()).then(|| String::from_utf16_lossy(&units))
            }
        };
        let pid = word_at(offset_of!(SYSTEM_PROCESS_INFORMATION, UniqueProcessId))?;
        out.insert(
            u32::try_from(pid).ok()?,
            Process {
                name,
                session: u32_at(offset_of!(SYSTEM_PROCESS_INFORMATION, SessionId))?,
                created: i64::from_le_bytes(field(CREATED, 8)?.try_into().ok()?),
                account: None,
            },
        );
        if next == 0 {
            return Some(out);
        }
        at = at.checked_add(next)?;
    }
}

/// Each process's account, from the terminal services' list. That is a second
/// snapshot, so an account is taken only where both agree on the session and
/// the name. Without the list, no account is known.
fn add_accounts(running: &mut HashMap<u32, Process>) {
    let mut level = 1u32;
    let mut rows: *mut WTS_PROCESS_INFO_EXW = ptr::null_mut();
    let mut count = 0u32;
    // Safety: every pointer is a live out-param; level 1 asks for
    // WTS_PROCESS_INFO_EXW rows, returned through the third-last parameter.
    let ok = unsafe {
        WTSEnumerateProcessesExW(
            WTS_CURRENT_SERVER_HANDLE,
            &mut level,
            ANY_SESSION,
            (&raw mut rows).cast(),
            &mut count,
        )
    };
    if ok == 0 || rows.is_null() {
        return;
    }
    // Safety: the call succeeded and returned `count` rows at `rows`, which
    // stay until they are freed below.
    for row in unsafe { std::slice::from_raw_parts(rows, count as usize) } {
        let Some(process) = running.get_mut(&row.ProcessId) else {
            continue;
        };
        if process.session == row.SessionId && same_name(row, process.name.as_deref()) {
            // A null SID: Windows does not tell this user.
            process.account = sid_from(row.pUserSid).ok();
        }
    }
    // Safety: allocated by the call above, with this type and count; no row is
    // used after this.
    unsafe { WTSFreeMemoryExW(WTSTypeProcessInfoLevel1, rows.cast(), count) };
}

/// Does `row` name the program `name`?
pub(super) fn same_name(row: &WTS_PROCESS_INFO_EXW, name: Option<&str>) -> bool {
    let (Some(name), false) = (name, row.pProcessName.is_null()) else {
        return false;
    };
    // `name` comes from a counted string, which may hold a NUL itself. The
    // row's string ends at its first one, so nothing is read after it.
    let len = name.encode_utf16().count();
    for (at, unit) in name.encode_utf16().chain([0]).enumerate() {
        // Safety: a NUL-terminated string of the live row, none of whose units
        // before `at` was the NUL.
        let theirs = unsafe { *row.pProcessName.add(at) };
        if theirs != unit || theirs == 0 {
            return theirs == unit && at == len;
        }
    }
    false
}
