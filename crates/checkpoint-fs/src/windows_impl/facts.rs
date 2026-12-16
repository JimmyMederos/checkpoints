//! What one handle says about an entry (B3): its identity, times, size,
//! attributes and links, and the change journal's word on it.
//!
//! The journal answers are what a later check leans on to say "this has not
//! changed since": NTFS gives every write, attribute change, rename and
//! time change a new USN (Update Sequence Number), and a USN cannot be set
//! back from user mode, where every time can. Both queries
//! (`FSCTL_READ_FILE_USN_DATA` on the entry, `FSCTL_QUERY_USN_JOURNAL` on any
//! handle of the volume) work for a standard user on a handle opened only
//! for attributes (measured; DESIGN §1.5).
//!
//! A volume whose journal is not active (or that has none: FAT, exFAT, some
//! network filesystems) answers no journal; a file the journal has not seen
//! since it was activated has USN 0. Neither is an answer to "unchanged", so
//! [`NtfsFacts::unchanged_since`] says it cannot tell.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::io::AsRawHandle;
use std::ptr;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{
    FileBasicInfo, FileStandardInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO,
    FILE_STANDARD_INFO,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

use super::identity::id_info;
use super::{
    nt_open_reparse, nt_open_self, Reparse, WinDir, FILE_OPEN, FILE_READ_ATTRIBUTES,
    FILE_SYNCHRONOUS_IO_NONALERT, SYNCHRONIZE,
};

/// `CTL_CODE(FILE_DEVICE_FILE_SYSTEM, 58, METHOD_NEITHER, FILE_ANY_ACCESS)`.
const FSCTL_READ_FILE_USN_DATA: u32 = 0x0009_00eb;
/// `CTL_CODE(FILE_DEVICE_FILE_SYSTEM, 61, METHOD_BUFFERED, FILE_ANY_ACCESS)`.
const FSCTL_QUERY_USN_JOURNAL: u32 = 0x0009_00f4;
/// The volume has no active journal, or one is being deleted.
const NO_JOURNAL: [i32; 3] = [
    1179, // ERROR_JOURNAL_NOT_ACTIVE
    1178, // ERROR_JOURNAL_DELETE_IN_PROGRESS
    1,    // ERROR_INVALID_FUNCTION: a filesystem without one
];

/// A volume's change journal as one query saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsnJournal {
    /// Changes when the journal is deleted and created again: USNs of
    /// different journals do not compare.
    pub id: u64,
    /// The USN the next change on the volume gets.
    pub next_usn: i64,
}

/// What one handle says about an entry. Times are FILETIME ticks (100 ns
/// since 1601, UTC), exactly as NTFS stores them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NtfsFacts {
    /// The 64-bit volume serial (`FILE_ID_INFO`).
    pub volume: u64,
    /// The 128-bit file id (`FILE_ID_INFO`).
    pub file_id: u128,
    pub creation_time: i64,
    pub last_access_time: i64,
    pub last_write_time: i64,
    /// The time of the last change to data or metadata. It can be set back
    /// like the others; the USN cannot.
    pub change_time: i64,
    pub attributes: u32,
    /// The end of file.
    pub size: u64,
    pub links: u32,
    pub directory: bool,
    /// The entry's USN, when the volume keeps a journal. 0 when the journal
    /// has not seen the entry change since it was activated.
    pub usn: Option<i64>,
    /// The volume's journal, when it has an active one.
    pub journal: Option<UsnJournal>,
}

/// How many names the open `file` has (hard links).
pub fn file_links(file: &File) -> io::Result<u32> {
    Ok(facts_of(file)?.links)
}

impl NtfsFacts {
    /// Is the entry `earlier` described the same entry, not changed since?
    /// Same volume, same id, same journal, same USN. `None` (cannot tell)
    /// when either look lacks a journal or a USN, or the USN is not
    /// positive (0: no change journaled since the journal began).
    pub fn unchanged_since(&self, earlier: &NtfsFacts) -> Option<bool> {
        if (self.volume, self.file_id) != (earlier.volume, earlier.file_id) {
            return Some(false);
        }
        let (now, then) = (self.journal?, earlier.journal?);
        if now.id != then.id {
            return None;
        }
        let (now_usn, then_usn) = (self.usn?, earlier.usn?);
        if now_usn <= 0 || then_usn <= 0 {
            return None;
        }
        Some(now_usn == then_usn)
    }
}

impl WinDir {
    /// [`NtfsFacts`] of this directory itself.
    pub fn ntfs_facts(&self) -> io::Result<NtfsFacts> {
        let file = nt_open_self(
            self.raw(),
            FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_SYNCHRONOUS_IO_NONALERT,
        )?;
        facts_of(&file)
    }

    /// [`NtfsFacts`] of the entry `name` itself (a link or junction is not
    /// followed), opened for attributes only, with full sharing.
    pub fn entry_ntfs_facts(&self, name: &OsStr) -> io::Result<NtfsFacts> {
        let file = nt_open_reparse(
            self.raw(),
            name,
            FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_OPEN,
            FILE_SYNCHRONOUS_IO_NONALERT,
            Reparse::OpenTheLink,
        )?;
        facts_of(&file)
    }
}

fn info<T>(handle: HANDLE, class: i32) -> io::Result<T> {
    // Safety: `T` is one of the plain-data FILE_*_INFO structs, for which all
    // zero bytes are valid; the out-param is sized for it and the caller
    // holds the handle.
    let mut out: T = unsafe { zeroed() };
    if unsafe {
        GetFileInformationByHandleEx(handle, class, (&raw mut out).cast(), size_of::<T>() as u32)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(out)
}

/// One `DeviceIoControl` into `out`; the bytes written, or the error.
fn fsctl(handle: HANDLE, code: u32, input: &[u8], out: &mut [u64]) -> io::Result<usize> {
    // Tests only: what a volume without a journal answers, or a file of which
    // the journal knows nothing.
    let asked = match code {
        FSCTL_QUERY_USN_JOURNAL => "usn-journal",
        _ => "file-usn",
    };
    if let Some(code) = super::disposition::forced_win32_error(asked) {
        return Err(io::Error::from_raw_os_error(code));
    }
    let mut written = 0u32;
    // Safety: both buffers are live for the call with the lengths given; the
    // handle is synchronous (opened with FILE_SYNCHRONOUS_IO_NONALERT), so no
    // OVERLAPPED is needed.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            code,
            if input.is_empty() {
                ptr::null()
            } else {
                input.as_ptr().cast()
            },
            input.len() as u32,
            out.as_mut_ptr().cast(),
            (out.len() * 8) as u32,
            &mut written,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(written as usize)
}

fn bytes(words: &[u64]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn no_journal(error: &io::Error) -> bool {
    error
        .raw_os_error()
        .is_some_and(|code| NO_JOURNAL.contains(&code))
}

/// The volume's journal, seen through any handle on it; `None` when it has
/// no active one.
fn journal(handle: HANDLE) -> io::Result<Option<UsnJournal>> {
    // USN_JOURNAL_DATA_V0: id (u64), first USN, next USN, ... (56 bytes; V1
    // and V2 only add fields after these).
    let mut out = [0u64; 10];
    match fsctl(handle, FSCTL_QUERY_USN_JOURNAL, &[], &mut out) {
        Ok(n) if n >= 24 => {
            let b = bytes(&out);
            Ok(Some(UsnJournal {
                id: u64::from_le_bytes(b[0..8].try_into().unwrap()),
                next_usn: i64::from_le_bytes(b[16..24].try_into().unwrap()),
            }))
        }
        Ok(n) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the journal query answered {n} bytes"),
        )),
        Err(e) if no_journal(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The entry's USN from its own journal record; `None` when the volume
/// keeps no journal.
fn usn(handle: HANDLE) -> io::Result<Option<i64>> {
    // Tests only: what a file answers that has not changed since the journal
    // was made.
    if super::disposition::forced_win32_error("file-usn") == Some(0) {
        return Ok(Some(0));
    }
    // READ_FILE_USN_DATA { MinMajorVersion: 2, MaxMajorVersion: 3 }: a V2
    // record has the USN at byte 24, a V3 one (128-bit references) at 40.
    let input: [u8; 4] = [2, 0, 3, 0];
    let mut out = [0u64; 128];
    match fsctl(handle, FSCTL_READ_FILE_USN_DATA, &input, &mut out) {
        Ok(n) => {
            let b = bytes(&out);
            let at = match (n, u16::from_le_bytes([b[4], b[5]])) {
                (n, 2) if n >= 32 => 24,
                (n, 3) if n >= 48 => 40,
                (n, major) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("a USN record of version {major} in {n} bytes"),
                    ))
                }
            };
            Ok(Some(i64::from_le_bytes(b[at..at + 8].try_into().unwrap())))
        }
        Err(e) if no_journal(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Everything [`NtfsFacts`] holds, from the one handle `file`.
///
/// The journal and the USN are read first: a change made while the rest is
/// read moves the USN past the one kept, so a later look sees a change.
/// Read last, the USN could already count a change the other facts miss.
pub(super) fn facts_of(file: &File) -> io::Result<NtfsFacts> {
    let handle = file.as_raw_handle() as HANDLE;
    let journal = journal(handle)?;
    let usn = usn(handle)?;
    let id = id_info(handle)?;
    let basic: FILE_BASIC_INFO = info(handle, FileBasicInfo)?;
    let standard: FILE_STANDARD_INFO = info(handle, FileStandardInfo)?;
    Ok(NtfsFacts {
        volume: id.VolumeSerialNumber,
        file_id: u128::from_le_bytes(id.FileId.Identifier),
        creation_time: basic.CreationTime,
        last_access_time: basic.LastAccessTime,
        last_write_time: basic.LastWriteTime,
        change_time: basic.ChangeTime,
        attributes: basic.FileAttributes,
        size: u64::try_from(standard.EndOfFile).unwrap_or(0),
        links: standard.NumberOfLinks,
        directory: standard.Directory != 0,
        usn,
        journal,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(volume: u64, id: u128, journal: Option<u64>, usn: Option<i64>) -> NtfsFacts {
        NtfsFacts {
            volume,
            file_id: id,
            creation_time: 0,
            last_access_time: 0,
            last_write_time: 0,
            change_time: 0,
            attributes: 0,
            size: 0,
            links: 1,
            directory: false,
            usn,
            journal: journal.map(|id| UsnJournal { id, next_usn: 99 }),
        }
    }

    #[test]
    fn unchanged_needs_the_same_entry_journal_and_usn() {
        let then = facts(1, 7, Some(5), Some(40));
        assert_eq!(
            facts(1, 7, Some(5), Some(40)).unchanged_since(&then),
            Some(true)
        );
        assert_eq!(
            facts(1, 7, Some(5), Some(41)).unchanged_since(&then),
            Some(false)
        );
        // Another entry, or another volume: changed, whatever the journal says.
        assert_eq!(facts(1, 8, None, None).unchanged_since(&then), Some(false));
        assert_eq!(
            facts(2, 7, Some(5), Some(40)).unchanged_since(&then),
            Some(false)
        );
        // No journal, a new journal, no USN, a USN not positive: cannot
        // tell.
        assert_eq!(facts(1, 7, None, Some(40)).unchanged_since(&then), None);
        assert_eq!(facts(1, 7, Some(6), Some(40)).unchanged_since(&then), None);
        assert_eq!(facts(1, 7, Some(5), None).unchanged_since(&then), None);
        for usn in [0, -1, i64::MIN] {
            let odd = facts(1, 7, Some(5), Some(usn));
            assert_eq!(odd.unchanged_since(&odd), None, "{usn}");
            assert_eq!(odd.unchanged_since(&then), None, "{usn}");
        }
    }
}
