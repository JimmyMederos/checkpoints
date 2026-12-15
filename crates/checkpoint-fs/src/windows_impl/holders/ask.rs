//! The question itself, put to one open entry: which processes use it, its
//! named streams included. And the two opens of the removal check.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::mem::zeroed;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::AsRawHandle;

use windows_sys::Wdk::Storage::FileSystem::{
    FileProcessIdsUsingFileInformation, NtQueryInformationFile, FILE_COMPLETE_IF_OPLOCKED,
};
use windows_sys::Win32::Foundation::{
    HANDLE, STATUS_BUFFER_OVERFLOW, STATUS_BUFFER_TOO_SMALL, STATUS_INFO_LENGTH_MISMATCH,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_WRITE_DATA,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use super::super::disposition::forced_win32_error;
use super::super::identity::id_info;
use super::super::workspace::stream_names;
use super::super::{
    nt_err, nt_open_reparse, nt_open_shared, nt_open_unchecked, Reparse, WinDir, FILE_OPEN,
    SHARE_ALL,
};
use super::malformed;
use super::processes::now;

/// Room for the answer about an entry few processes use.
const FIRST_BUFFER: usize = 512;
/// More than every process a system can hold.
const LARGEST_BUFFER: usize = 16 << 20;

/// One process seen using one entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Use {
    pub pid: u32,
    /// The named stream it uses (`:name`), when not the entry's own data.
    pub stream: Option<String>,
    /// When the answer came, in FILETIME ticks.
    pub answered_at: i64,
}

/// What one entry answered.
#[derive(Debug, Default)]
pub(super) struct Users {
    /// Every process but this one.
    pub uses: Vec<Use>,
    /// Does this process use the entry's own data, by another handle than
    /// the one it asked through (which the kernel leaves out)?
    pub own: bool,
    /// Why the answer is not whole. What was seen before it still counts.
    pub failed: Option<io::Error>,
}

/// Ask the entry `file` is open on, then each of its named streams: an answer
/// covers one stream only (measured: a program with `a.txt:side` open is in
/// the answer of `a.txt:side` and not in that of `a.txt`). Directories have
/// named streams too.
pub(super) fn users_of(file: &File) -> Users {
    let mut users = Users::default();
    users.failed = ask_all(file, &mut users).err();
    users
}

/// The answer of an entry this process is known to hold by another handle. One
/// that leaves this process out comes from a system that does not really
/// answer, and its empty list would read as free.
pub(super) fn vouched(mut users: Users) -> Users {
    if !users.own {
        users.failed.get_or_insert_with(|| {
            io::Error::other("the system's answer leaves out this process, which holds the entry")
        });
    }
    users
}

fn ask_all(file: &File, users: &mut Users) -> io::Result<()> {
    let me = std::process::id();
    let mut ask = |file: &File, stream: Option<&str>| -> io::Result<bool> {
        let pids = process_ids(file, FIRST_BUFFER)?;
        let answered_at = now();
        let own = pids.contains(&me);
        let others = pids.into_iter().filter(|pid| *pid != me);
        users.uses.extend(others.map(|pid| Use {
            pid,
            stream: stream.map(str::to_string),
            answered_at,
        }));
        Ok(own)
    };
    users.own = ask(file, None)?;
    for stream in stream_names(file)? {
        let shown = String::from_utf16_lossy(&stream);
        // The entry's own data, already asked; Windows does not fix its case.
        if shown.eq_ignore_ascii_case("::$DATA") {
            continue;
        }
        match open_stream(file, &stream) {
            Ok(opened) => {
                let shown = shown.rsplit_once(':').map_or(&*shown, |(name, _)| name);
                ask(&opened, Some(shown))?;
            }
            // Removed since it was listed.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Open the named stream `stream` (`:name:$DATA`, as the kernel listed it) of
/// the entry `file` is open on, for attributes only.
///
/// Relative to the ENTRY's handle, so no name is looked up in a directory and
/// no other file can answer. This is the one way past the colon ban of
/// `check_component`, and it takes nothing but a stream's name: exactly the
/// two colons, no separator. The stream must then be the same file.
fn open_stream(file: &File, stream: &[u16]) -> io::Result<File> {
    if !is_stream_name(stream) {
        return Err(malformed("stream name"));
    }
    if let Some(code) = forced_win32_error("open-stream") {
        return Err(io::Error::from_raw_os_error(code));
    }
    let opened = nt_open_unchecked(
        file.as_raw_handle() as HANDLE,
        &OsString::from_wide(stream),
        FILE_READ_ATTRIBUTES,
        FILE_OPEN,
        0,
        Reparse::OpenTheLink,
        SHARE_ALL,
    )?;
    if identity(&opened)? != identity(file)? {
        return Err(malformed("stream: it belongs to another file"));
    }
    Ok(opened)
}

pub(super) fn is_stream_name(stream: &[u16]) -> bool {
    const COLON: u16 = b':' as u16;
    stream.len() > 2
        && stream[0] == COLON
        && stream[1] != COLON
        && stream.iter().filter(|unit| **unit == COLON).count() == 2
        && !stream
            .iter()
            .any(|unit| matches!(*unit, 0 | 0x2f /* / */ | 0x5c /* \ */))
}

fn identity(file: &File) -> io::Result<(u64, u128)> {
    let info = id_info(file.as_raw_handle() as HANDLE)?;
    Ok((
        info.VolumeSerialNumber,
        u128::from_le_bytes(info.FileId.Identifier),
    ))
}

/// The 64-bit file reference of the entry `file` is open on: all of its id on
/// NTFS, and what a listing gives.
pub(super) fn reference(file: &File) -> io::Result<u64> {
    u64::try_from(identity(file)?.1)
        .map_err(|_| io::Error::other("the volume's file ids are 128-bit, not NTFS's"))
}

/// Open the entry `name` of `dir` to ask it: attributes only (no other
/// handle's share mode refuses that), the link itself, never across a bind
/// link.
pub(super) fn open_entry(dir: &WinDir, name: &OsStr) -> io::Result<File> {
    nt_open_reparse(
        dir.raw(),
        name,
        FILE_READ_ATTRIBUTES,
        FILE_OPEN,
        0,
        Reparse::OpenTheLink,
    )
}

/// The two opens a removal stands or falls with, made and closed again (B13).
/// Neither changes the file (tested: data, attributes, every time, the USN).
///
/// - `FILE_WRITE_DATA`, sharing everything, is refused for an image: a loaded
///   DLL or a running program, whose delete is refused later.
/// - `DELETE`, not sharing writes, is the removal's own open
///   (`workspace::remove_file`): refused while a program has the file open for
///   writing, has it mapped for writing with its handles closed, or has the
///   file or one of its streams open without sharing deletes. A program that
///   writes to a STREAM and shares everything refuses neither (measured).
///
/// One after the other, since the second would refuse the first. While one is
/// open, some few microseconds, another program's open that conflicts with it
/// fails: the tree is about to be removed.
///
/// Neither waits. A program that holds an oplock on the file (it asked to be
/// told before anyone else opens it) is told by these opens, and a plain open
/// then waits until it answers, for ever if it never does (measured). With
/// `FILE_COMPLETE_IF_OPLOCKED` that is an error, as any refusal. Every other
/// open of the scan is for attributes only, or of a directory, and breaks no
/// oplock (measured).
pub(super) fn removal_opens(dir: &WinDir, name: &OsStr) -> io::Result<File> {
    let open = |access, share| {
        nt_open_shared(
            dir.raw(),
            name,
            access,
            FILE_OPEN,
            FILE_COMPLETE_IF_OPLOCKED,
            Reparse::OpenTheLink,
            share,
        )
    };
    drop(open(FILE_WRITE_DATA, SHARE_ALL)?);
    open(DELETE, FILE_SHARE_READ | FILE_SHARE_DELETE)
}

/// Every process using the stream `file` is open on, except through this very
/// handle. `room` is the first buffer's size.
///
/// An error is an error: a volume or a Windows that does not know the question
/// refuses it, and that is never an empty answer.
pub(super) fn process_ids(file: &File, room: usize) -> io::Result<Vec<u32>> {
    if let Some(code) = forced_win32_error("process-ids") {
        return Err(io::Error::from_raw_os_error(code));
    }
    let mut room = room;
    loop {
        // u64 storage aligns the ids.
        let mut buffer = vec![0u64; room.div_ceil(8)];
        let bytes_len = buffer.len() * 8;
        let mut iosb: IO_STATUS_BLOCK = unsafe { zeroed() };
        // Safety: `buffer` is a live allocation of `bytes_len` bytes, `iosb` a
        // live out-param, and the caller holds the handle.
        let status = unsafe {
            NtQueryInformationFile(
                file.as_raw_handle() as HANDLE,
                &mut iosb,
                buffer.as_mut_ptr().cast(),
                bytes_len as u32,
                FileProcessIdsUsingFileInformation,
            )
        };
        if matches!(
            status,
            STATUS_INFO_LENGTH_MISMATCH | STATUS_BUFFER_OVERFLOW | STATUS_BUFFER_TOO_SMALL
        ) && bytes_len < LARGEST_BUFFER
        {
            // It says how much it needs unless not even the count fits
            // (measured), and processes come and go, so always grow.
            room = iosb
                .Information
                .max(bytes_len * 2)
                .clamp(FIRST_BUFFER, LARGEST_BUFFER);
            continue;
        }
        if status < 0 {
            return Err(nt_err(status));
        }
        let filled = buffer.iter().take(iosb.Information.div_ceil(8));
        let bytes: Vec<u8> = filled.flat_map(|word| word.to_le_bytes()).collect();
        return bytes
            .get(..iosb.Information)
            .and_then(parse_process_ids)
            .ok_or_else(|| malformed("list of processes"));
    }
}

/// `FILE_PROCESS_IDS_USING_FILE_INFORMATION`: a count (u32), then that many
/// pointer-sized ids. `None` when the count names ids that were not written.
pub(super) fn parse_process_ids(bytes: &[u8]) -> Option<Vec<u32>> {
    const ID: usize = size_of::<usize>();
    let count = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
    if count == 0 {
        return Some(Vec::new());
    }
    let ids = bytes.get(ID..count.checked_add(1)?.checked_mul(ID)?)?;
    ids.as_chunks::<ID>()
        .0
        .iter()
        .map(|id| u32::try_from(usize::from_le_bytes(*id)).ok())
        .collect()
}
