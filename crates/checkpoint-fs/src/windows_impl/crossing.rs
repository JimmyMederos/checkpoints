//! The no-crossing check for names a filter virtualizes (bind links).
//!
//! A bind link (`CreateBindLink`, Windows 11 24H2, administrators only) makes
//! a directory or file appear under a name it does not have. It is not a
//! reparse point, so `OBJ_DONT_REPARSE` does not refuse it, and the name, the
//! final path and the file id of the opened handle all show the virtual
//! location. What the filter does not rewrite is the list of the object's own
//! names (`FileHardLinkInformation`): each entry is the 64-bit file reference
//! of the directory that really holds a name, and that name. (The 128-bit
//! `FileHardLinkFullIdInformation` is refused by NTFS with
//! `STATUS_INVALID_PARAMETER`, measured on Windows 11 26100.) An entry opened by the
//! name `name` relative to the held directory `parent` is that directory's own
//! entry only if one of its names is `name` in `parent`. Anything else is a
//! crossing, refused as `fs/mount-boundary` (docs/HAZARDS.md W26).
//!
//! Measured (2026-12, Windows 11 26100): a plain directory link, a merged
//! link, a link whose virtual path is the tree root and a link on a single
//! file each fail this check at the linked entry, and every ordinary entry,
//! hard links included, passes it.
//!
//! A volume that cannot answer the query (FAT, exFAT, some network shares)
//! cannot show that a name is the directory's own, so the open is refused as
//! `fs/mount-guard-unavailable`: ckpt supports NTFS on Windows.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::mem::{offset_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path};

use windows_sys::Wdk::Storage::FileSystem::{
    FileHardLinkInformation, NtQueryInformationFile, FILE_LINKS_INFORMATION,
    FILE_LINK_ENTRY_INFORMATION,
};
use windows_sys::Win32::Foundation::{
    HANDLE, STATUS_BUFFER_OVERFLOW, STATUS_BUFFER_TOO_SMALL, STATUS_INFO_LENGTH_MISMATCH,
};
use windows_sys::Win32::Globalization::{CompareStringOrdinal, CSTR_EQUAL};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use crate::backend::NameCrossing;

/// The volume and 64-bit file reference of the object behind `handle`: what
/// `FileHardLinkInformation` names a parent by.
fn id_of(handle: HANDLE) -> io::Result<(u32, u64)> {
    let info = super::file_information(handle)?;
    Ok((
        info.dwVolumeSerialNumber,
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

/// One of an object's own names: the id of the directory that holds it, and
/// the name in UTF-16.
type Link = (u64, Vec<u16>);

/// The object's own names.
fn links(handle: HANDLE) -> Result<Vec<Link>, i32> {
    // u64 storage keeps the entries' u32 fields aligned.
    let mut buffer = vec![0u64; 64];
    loop {
        let bytes_len = buffer.len() * 8;
        let mut iosb: IO_STATUS_BLOCK = unsafe { zeroed() };
        // Safety: `buffer` is a live allocation of `bytes_len` bytes and
        // `iosb` a live out-param; the handle is held by the caller.
        let status = unsafe {
            NtQueryInformationFile(
                handle,
                &mut iosb,
                buffer.as_mut_ptr().cast(),
                bytes_len as u32,
                FileHardLinkInformation,
            )
        };
        if status == STATUS_BUFFER_OVERFLOW
            || status == STATUS_BUFFER_TOO_SMALL
            || status == STATUS_INFO_LENGTH_MISMATCH
        {
            // BytesNeeded, when the kernel filled it in; doubling otherwise.
            let needed = (buffer[0] & 0xffff_ffff) as usize;
            let next = needed.max(bytes_len * 2);
            if next > 16 << 20 {
                return Err(status);
            }
            buffer = vec![0u64; next.div_ceil(8)];
            continue;
        }
        if status < 0 {
            return Err(status);
        }
        // Safety: the buffer is initialized u64s, read as bytes in bounds.
        let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), bytes_len) };
        return parse_links(bytes).ok_or(STATUS_INFO_LENGTH_MISMATCH);
    }
}

fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// Parse a `FILE_LINKS_INFORMATION` buffer; `None` if it is malformed.
fn parse_links(bytes: &[u8]) -> Option<Vec<Link>> {
    let count = read_u32(bytes, offset_of!(FILE_LINKS_INFORMATION, EntriesReturned))?;
    let mut at = offset_of!(FILE_LINKS_INFORMATION, Entry);
    let mut out = Vec::new();
    for _ in 0..count {
        let next = read_u32(
            bytes,
            at + offset_of!(FILE_LINK_ENTRY_INFORMATION, NextEntryOffset),
        )? as usize;
        let id_at = at + offset_of!(FILE_LINK_ENTRY_INFORMATION, ParentFileId);
        let parent = u64::from_le_bytes(bytes.get(id_at..id_at + 8)?.try_into().ok()?);
        let chars = read_u32(
            bytes,
            at + offset_of!(FILE_LINK_ENTRY_INFORMATION, FileNameLength),
        )? as usize;
        let name_at = at + offset_of!(FILE_LINK_ENTRY_INFORMATION, FileName);
        let name = bytes
            .get(name_at..name_at.checked_add(chars.checked_mul(2)?)?)?
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        out.push((parent, name));
        if next == 0 {
            break;
        }
        at = at.checked_add(next)?;
    }
    Some(out)
}

/// The same name to NTFS (ordinal, case-insensitive with the system's
/// upper-case table).
fn same_name(a: &[u16], b: &[u16]) -> bool {
    if a == b {
        return true;
    }
    let (Ok(la), Ok(lb)) = (i32::try_from(a.len()), i32::try_from(b.len())) else {
        return false;
    };
    // Safety: both slices are live for the call and their lengths are given.
    unsafe { CompareStringOrdinal(a.as_ptr(), la, b.as_ptr(), lb, 1) == CSTR_EQUAL }
}

fn cannot_tell(status: i32) -> io::Error {
    io::Error::other(NameCrossing::CannotTell(format!(
        "the volume could not list the entry's own names (NTSTATUS 0x{:08x})",
        status as u32
    )))
}

/// What the look at an opened entry found.
#[derive(Debug, PartialEq)]
pub(super) enum Own {
    /// One of its names is this name in this directory.
    Yes,
    /// It has no name at all: deleted (POSIX semantics) since it was opened,
    /// its one link now in `$Extend\$Deleted` (measured). Nothing is reachable
    /// through it any more; the name may already hold a newer entry.
    Deleted,
}

/// Is `opened` the entry `name` of the directory `parent` itself? A
/// [`NameCrossing`] error when it is somewhere else.
pub(super) fn check_own_entry(parent: HANDLE, name: &OsStr, opened: &File) -> io::Result<Own> {
    let (volume, held) = id_of(parent)?;
    let opened = opened.as_raw_handle() as HANDLE;
    let own = links(opened).map_err(cannot_tell)?;
    let name: Vec<u16> = name.encode_wide().collect();
    let info = super::file_information(opened)?;
    if info.dwVolumeSerialNumber == volume
        && own
            .iter()
            .any(|(id, link)| *id == held && same_name(link, &name))
    {
        return Ok(Own::Yes);
    }
    if info.nNumberOfLinks == 0 {
        return Ok(Own::Deleted);
    }
    Err(io::Error::other(NameCrossing::Crossed))
}

/// Open the existing entry `name` of the directory `parent` with `open` and
/// return it only if it is that directory's own entry (I5): a bind link is
/// not a reparse point, so `OBJ_DONT_REPARSE` lets it through. The look needs
/// `FILE_READ_ATTRIBUTES`, which listing the directory already grants.
///
/// A name renamed between the open and the look also fails the look; a
/// second open and look tells it from a crossing, which fails both. An entry
/// deleted (or replaced by a rename) since the open has no name to look at:
/// the name is opened again for what holds it now, and if that keeps
/// vanishing, the deleted entry is what was opened, as on Linux.
pub(super) fn open_own(
    parent: HANDLE,
    name: &OsStr,
    mut open: impl FnMut() -> io::Result<File>,
) -> io::Result<File> {
    let mut crossed_once = false;
    let mut attempts = 0;
    loop {
        attempts += 1;
        let file = open()?;
        match check_own_entry(parent, name, &file) {
            Ok(Own::Yes) => return Ok(file),
            Ok(Own::Deleted) if attempts >= 4 => return Ok(file),
            Ok(Own::Deleted) => {}
            Err(e) if !crossed_once && is_crossed(&e) => crossed_once = true,
            Err(e) => return Err(e),
        }
    }
}

/// A crossing, as opposed to the entry having been renamed between the open
/// and the look (which a second open and look tells apart).
fn is_crossed(e: &io::Error) -> bool {
    e.get_ref()
        .and_then(|inner| inner.downcast_ref::<NameCrossing>())
        .is_some_and(|crossing| matches!(crossing, NameCrossing::Crossed))
}

/// The root check: is the directory `root`, opened by `path`, its parent's
/// entry under its own final name? The path the handle reports (the virtual
/// one under a bind link) gives the parent and the name; the parent is opened
/// by that path. A volume's root directory has no parent and is not checked.
pub(super) fn check_root(root: &File) -> io::Result<()> {
    let path = super::handle_path_as(root, super::VOLUME_NAME_GUID)
        .or_else(|_| super::handle_path(root))?;
    let (Some(parent), Some(Component::Normal(name))) =
        (path.parent(), path.components().next_back())
    else {
        return Ok(());
    };
    let parent = open_parent(parent)?;
    check_own_entry(parent.as_raw_handle() as HANDLE, name, root).map(drop)
}

fn open_parent(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
    };
    std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(super::SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(parent: u64, name: &str, last: bool) -> Vec<u8> {
        let name: Vec<u16> = name.encode_utf16().collect();
        let mut out = Vec::new();
        let size = 20 + name.len() * 2;
        let padded = size.div_ceil(8) * 8;
        out.extend_from_slice(&(if last { 0 } else { padded as u32 }).to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&parent.to_le_bytes());
        out.extend_from_slice(&(name.len() as u32).to_le_bytes());
        for unit in name {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out.resize(padded, 0);
        out
    }

    #[test]
    fn parses_every_link_and_refuses_a_short_buffer() {
        let mut buffer = Vec::new();
        buffer.extend_from_slice(&0u32.to_le_bytes());
        buffer.extend_from_slice(&2u32.to_le_bytes());
        buffer.extend(entry(1, "a.txt", false));
        buffer.extend(entry(2, "other name", true));
        let links = parse_links(&buffer).unwrap();
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].0, 1);
        assert_eq!(String::from_utf16(&links[1].1).unwrap(), "other name");
        assert!(parse_links(&buffer[..buffer.len() - 20]).is_none());
    }

    /// The answer NTFS gave for a directory `qdir` (Windows 11 26100).
    #[test]
    fn parses_a_buffer_ntfs_returned() {
        let raw: [u8; 40] = [
            0x28, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xbd, 0x41, 0x12, 0, 0, 0, 0x19, 0,
            4, 0, 0, 0, 0x71, 0, 0x64, 0, 0x69, 0, 0x72, 0, 0, 0, 0, 0,
        ];
        let links = parse_links(&raw).unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].0, 0x0019_0000_0012_41bd);
        assert_eq!(String::from_utf16(&links[0].1).unwrap(), "qdir");
    }

    #[test]
    fn names_compare_as_ntfs_does() {
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        assert!(same_name(&w("Readme.TXT"), &w("readme.txt")));
        assert!(same_name(&w("ÄBC"), &w("äbc")));
        assert!(!same_name(&w("a"), &w("b")));
        assert!(!same_name(&w("a"), &w("a.")));
    }
}
