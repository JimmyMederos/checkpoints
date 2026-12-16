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
//! entry only if one of its links is in `parent` (identity: the file reference
//! of the directory that holds the link, on the same volume) and that link is
//! the one `name` named. Anything else is a crossing, refused as
//! `fs/mount-boundary` (docs/HAZARDS.md W26).
//!
//! Identity decides containment: an entry with no link in `parent` is outside
//! it, whatever it is called. The name is still needed for one case identity
//! cannot see, a bind link whose backing is a SIBLING in the same directory
//! (one entry of the tree shown under a second name, so a restore deleting
//! under one name would delete the other). NTFS opens an entry by more than
//! one spelling, while its link lists one: the comparison is normalised to
//! what NTFS itself treats as the same name, so it can only refuse an alias,
//! never accept an entry identity refused:
//! - letter case: `CompareStringOrdinal` ignoring case. That is the running
//!   system's upper-case table; NTFS folds with the volume's `$UpCase`,
//!   written when the volume was formatted. A pair of letters the system
//!   folds but the volume does not (one added to Unicode since the format)
//!   can name two siblings that NTFS keeps apart, and a bind link under one
//!   spelling to the other would pass. That is an OPEN residual, not a
//!   harmless alias: a restore deleting or overwriting the link would reach
//!   the sibling it shows (the hazard the name check exists for), and if the
//!   backing is hard-linked both here (under the other spelling) and outside
//!   the tree, unlinking the link would unlink the outside name. It needs a
//!   volume formatted by an older Windows, a letter pair new to Unicode since
//!   then, and an administrator-made bind link; Windows has no user-mode call
//!   that compares with a volume's own `$UpCase`, so it stays open
//!   (docs/HAZARDS.md W26). A pair the volume folds and the system does not
//!   fails closed (refused);
//! - the 8.3 alias (`RUNNER~1` for `runneradmin`, the CI runner's TEMP): the
//!   link lists only the long name, so a name that is not the long name is
//!   compared with the opened entry's short name
//!   (`FileAlternateNameInformation`). That is the short name of the LINK the
//!   handle was opened through (measured: one file hard-linked as
//!   `Q\outside_long_name.txt`, short `OUTSID~1.TXT`, and `P\local_name.txt`
//!   answers `OUTSID~1.TXT` through the first and no short name through the
//!   second; a bind link `P\OUTSID~1.TXT` to the first answers
//!   `OUTSID~1.TXT` while its link list names `P`). So it is consulted only
//!   for an entry with exactly one link, in this directory: then the link
//!   opened is that one. A bind link does not rewrite it (measured: a sibling
//!   link opened by its own short name answers the backing's short name, or
//!   none);
//! - trailing dots and spaces, and `\\?\` prefixes, are Win32 path rewrites:
//!   a handle-relative NT open takes the name as given (and `check_component`
//!   refuses a trailing dot or space), and the root's name comes from the
//!   final path the handle reports.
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
    FileAlternateNameInformation, FileHardLinkInformation, NtQueryInformationFile,
    FILE_LINKS_INFORMATION, FILE_LINK_ENTRY_INFORMATION,
};
use windows_sys::Win32::Foundation::{
    HANDLE, STATUS_BUFFER_OVERFLOW, STATUS_BUFFER_TOO_SMALL, STATUS_INFO_LENGTH_MISMATCH,
};
use windows_sys::Win32::Globalization::{CompareStringOrdinal, CSTR_EQUAL};
use windows_sys::Win32::Storage::FileSystem::{
    FileStandardInfo, GetFileInformationByHandleEx, FILE_STANDARD_INFO,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use crate::backend::NameCrossing;

/// The full volume serial and the 64-bit file reference of the object behind
/// `handle`: what `FileHardLinkInformation` names a parent by. Cannot-tell
/// when the volume gives no identity (a zero serial or id, as some network
/// and FUSE-style filesystems do) or a 128-bit id that a 64-bit reference
/// cannot name (ReFS): comparing truncated ids could take another directory
/// for this one.
///
/// The volume serial is what tells volume roots apart (every NTFS root is
/// file 5); a bind link does not virtualize it (measured: a handle opened
/// through a link on E: to a directory on C: reports C:'s serial).
fn id_of(handle: HANDLE) -> io::Result<(u64, u64)> {
    let info = super::identity::id_info(handle)
        .map_err(|e| unknown(format!("the volume gave no file id ({e})")))?;
    let id = info.FileId.Identifier;
    let (low, high) = id.split_at(8);
    if info.VolumeSerialNumber == 0 || id.iter().all(|&b| b == 0) {
        return Err(unknown(
            "the volume gives no volume serial or file id".to_string(),
        ));
    }
    if high.iter().any(|&b| b != 0) {
        return Err(unknown(
            "the volume's file ids are 128-bit (ReFS), which its list of an entry's names \
             cannot name"
                .to_string(),
        ));
    }
    Ok((
        info.VolumeSerialNumber,
        u64::from_le_bytes(low.try_into().expect("eight bytes")),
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
        // Only the bytes the kernel says it wrote are the answer.
        let written = iosb.Information;
        if written > bytes_len {
            return Err(STATUS_INFO_LENGTH_MISMATCH);
        }
        // Safety: the buffer is initialized u64s, read as bytes in bounds
        // (`written` <= its length).
        let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), written) };
        return parse_links(bytes).ok_or(STATUS_INFO_LENGTH_MISMATCH);
    }
}

fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

/// Parse a `FILE_LINKS_INFORMATION` answer; `None` if it is malformed: shorter
/// than its header, an entry or a name past its end, or a chain of entries
/// that ends before `EntriesReturned` of them.
fn parse_links(bytes: &[u8]) -> Option<Vec<Link>> {
    if bytes.len() < offset_of!(FILE_LINKS_INFORMATION, Entry) {
        return None;
    }
    let count = read_u32(bytes, offset_of!(FILE_LINKS_INFORMATION, EntriesReturned))?;
    let mut at = offset_of!(FILE_LINKS_INFORMATION, Entry);
    let mut out = Vec::new();
    for _ in 0..count {
        let field = |offset: usize| at.checked_add(offset);
        let next = read_u32(
            bytes,
            field(offset_of!(FILE_LINK_ENTRY_INFORMATION, NextEntryOffset))?,
        )? as usize;
        let id_at = field(offset_of!(FILE_LINK_ENTRY_INFORMATION, ParentFileId))?;
        let parent = u64::from_le_bytes(bytes.get(id_at..id_at.checked_add(8)?)?.try_into().ok()?);
        let chars = read_u32(
            bytes,
            field(offset_of!(FILE_LINK_ENTRY_INFORMATION, FileNameLength))?,
        )? as usize;
        let name_at = field(offset_of!(FILE_LINK_ENTRY_INFORMATION, FileName))?;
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
    (out.len() == count as usize).then_some(out)
}

/// The same name, ignoring case with the running system's upper-case table
/// (ordinal; see the module docs on how that can differ from the volume's).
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

/// The entry's own 8.3 name, if it has one (`FILE_NAME_INFORMATION`: the
/// length in bytes, then the name).
fn short_name(handle: HANDLE) -> Option<Vec<u16>> {
    // u64 storage keeps the u32 length aligned; an 8.3 name is 12 characters.
    let mut buffer = [0u64; 8];
    let mut iosb: IO_STATUS_BLOCK = unsafe { zeroed() };
    // Safety: `buffer` is live for its 64 bytes and `iosb` a live out-param;
    // the handle is held by the caller.
    let status = unsafe {
        NtQueryInformationFile(
            handle,
            &mut iosb,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            FileAlternateNameInformation,
        )
    };
    if status < 0 {
        return None;
    }
    // Only what the kernel says it wrote, and whole UTF-16 units.
    let bytes: Vec<u8> = buffer.iter().flat_map(|word| word.to_le_bytes()).collect();
    let bytes = bytes.get(..iosb.Information)?;
    let len = read_u32(bytes, 0)? as usize;
    if !len.is_multiple_of(2) {
        return None;
    }
    let name: Vec<u16> = bytes
        .get(4..4usize.checked_add(len)?)?
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    (!name.is_empty()).then_some(name)
}

/// The kernel's count of the entry's names, and whether a delete is pending.
fn standard_info(handle: HANDLE) -> io::Result<FILE_STANDARD_INFO> {
    let mut info: FILE_STANDARD_INFO = unsafe { zeroed() };
    // Safety: `info` is a correctly sized live out-param; the caller holds
    // `handle` for the call.
    if unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileStandardInfo,
            (&raw mut info).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

fn unknown(why: String) -> io::Error {
    io::Error::other(NameCrossing::CannotTell(why))
}

fn cannot_tell(status: i32) -> io::Error {
    unknown(format!(
        "the volume could not list the entry's own names (NTSTATUS 0x{:08x})",
        status as u32
    ))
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
    let (opened_volume, _) = id_of(opened)?;
    let info = standard_info(opened)?;
    let in_parent: Vec<&[u16]> = own
        .iter()
        .filter(|(id, _)| *id == held)
        .map(|(_, link)| link.as_slice())
        .collect();
    if opened_volume == volume && !in_parent.is_empty() {
        // Identity holds; the name must be one of this entry's own spellings:
        // a long name, or the short name of its one link (module docs).
        let one_link_here = info.NumberOfLinks == 1 && own.len() == 1;
        if in_parent.iter().any(|link| same_name(link, &name))
            || (one_link_here && short_name(opened).is_some_and(|short| same_name(&short, &name)))
        {
            return Ok(Own::Yes);
        }
    }
    // Deleted: no name counts any more AND the kernel has a delete pending
    // on it. The link list is not empty then (measured: the one link moves
    // to `$Extend\$Deleted`), so the list cannot say it; a filesystem that
    // answered zero links for a live entry would still not have a delete
    // pending, and is not taken for a deleted entry.
    if info.NumberOfLinks == 0 && info.DeletePending != 0 {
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
///
/// A root renamed between its final path and the look fails the look once;
/// the path is read and looked at again, as `open_own` does.
pub(super) fn check_root(root: &File) -> io::Result<()> {
    let mut crossed_once = false;
    loop {
        let path = super::handle_path_as(root, super::VOLUME_NAME_GUID)
            .or_else(|_| super::handle_path(root))?;
        let (Some(parent), Some(Component::Normal(name))) =
            (path.parent(), path.components().next_back())
        else {
            return Ok(());
        };
        let parent = open_parent(parent)?;
        match check_own_entry(parent.as_raw_handle() as HANDLE, name, root) {
            Err(e) if !crossed_once && is_crossed(&e) => crossed_once = true,
            Ok(Own::Yes) => return Ok(()),
            // A root deleted while it is opened is no root to work in.
            Ok(Own::Deleted) => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "the directory was deleted while it was opened",
                ))
            }
            Err(e) => return Err(e),
        }
    }
}

/// Refuse a path that a bind link is on the way of, at any folder down to
/// `path` itself: what is there has another path too.
pub fn no_bind_link_on_the_way(path: &Path) -> Result<(), checkpoint_format::CheckpointError> {
    for at in path.ancestors().filter(|at| at.file_name().is_some()) {
        open_parent(at)
            .and_then(|folder| check_root(&folder))
            .map_err(|e| {
                crate::error::io(e, "look for a bind link on the way", &at.to_string_lossy())
            })?;
    }
    Ok(())
}

impl super::WinDir {
    /// The folder's path now, by its drive's letter.
    pub(crate) fn drive_path(&self) -> io::Result<std::path::PathBuf> {
        super::handle_path(&self.file)
    }
}

/// Is the folder at `path` the root of a volume, by whatever path it is
/// reached: a drive, a folder a volume is mounted in, a `subst` drive of one?
pub fn is_volume_root(path: &Path) -> io::Result<bool> {
    let path = super::handle_path_as(&open_parent(path)?, super::VOLUME_NAME_GUID)?;
    Ok(path.file_name().is_none())
}

fn open_parent(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
    };
    // waits: no, it reads attributes only (the access list would wait).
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

    /// The volume that holds the temporary folder, opened for its attributes.
    #[test]
    fn only_the_root_of_a_volume_is_one() {
        let folder = std::env::temp_dir();
        assert!(!is_volume_root(&folder).unwrap());
        let drive = folder.ancestors().last().unwrap();
        assert!(is_volume_root(drive).unwrap());
        // The volume by its own name, as a folder it is mounted in leads to it.
        let by_name = super::super::handle_path_as(
            &open_parent(drive).unwrap(),
            super::super::VOLUME_NAME_GUID,
        );
        assert!(is_volume_root(&by_name.unwrap()).unwrap());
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
        // Shorter than the header: what an Information of 0 leaves.
        assert!(parse_links(&[]).is_none());
        assert!(parse_links(&buffer[..7]).is_none());
        // The chain ends (NextEntryOffset 0) before EntriesReturned entries.
        let mut early = Vec::new();
        early.extend_from_slice(&0u32.to_le_bytes());
        early.extend_from_slice(&2u32.to_le_bytes());
        early.extend(entry(1, "a.txt", true));
        early.extend(entry(2, "other name", true));
        assert!(parse_links(&early).is_none());
        // More entries than the count claims are not read past it.
        let mut one = buffer.clone();
        one[4..8].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(parse_links(&one).unwrap().len(), 1);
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
