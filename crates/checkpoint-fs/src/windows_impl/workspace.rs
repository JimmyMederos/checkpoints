//! Workspace removal (Windows parity DESIGN B6a, B6b, B6d, B6e, review
//! round 2's B4(a)) and the directory flush (B9). Part of the Windows
//! backend, under its scoped `allow(unsafe_code)`.
//!
//! A workspace removal (a reclaim's delete, a recycle's clear, a staging
//! cleanup) differs from the restore verbs' unlink in four ways:
//!
//! - a read-only entry is deleted too (`IGNORE_READONLY`, files and
//!   directories), and only through `FileDispositionInfoEx` with POSIX
//!   semantics: a volume or a Windows without it is refused, never served by
//!   the legacy call after clearing the attribute (the attribute belongs to
//!   the file, so clearing it changes every other hard link's too);
//! - a regular file is opened so that writers are kept out
//!   (`SHARE_READ | SHARE_DELETE`) before it is marked: a program holding it
//!   open for writing, or mapped for writing with its handle closed, makes
//!   the open fail with a sharing violation instead of losing its writes to
//!   an unlinked file. Only a link to another name (a name surrogate) may go
//!   through a handle that shares everything, and the kind is read from that
//!   very handle;
//! - a reparse point whose tag is not a name surrogate (a cloud files
//!   placeholder, WOF, dedup, an AF_UNIX socket, a container layer) is
//!   refused: it is the entry itself, not a link, and deleting a cloud
//!   placeholder deletes it in the cloud. So is an entry whose attributes say
//!   that its content is elsewhere, tag or not, and both are read from the
//!   handle that deletes;
//! - a directory that compares names exactly (case-sensitive) is refused
//!   before anything in it is touched (D7).
//!
//! Named data streams other than `Zone.Identifier` go with their file; the
//! count is returned so the caller can say so (W7: they are never saved).

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::mem::size_of;
use std::os::windows::io::AsRawHandle;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{
    FileAttributeTagInfo, FileDispositionInfoEx, FileStreamInfo, FlushFileBuffers,
    GetFileInformationByHandleEx, SetFileInformationByHandle, DELETE, FILE_ACCESS_RIGHTS,
    FILE_ADD_FILE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
    FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO_EX, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, READ_CONTROL, SYNCHRONIZE,
};

use super::disposition::{extended_unsupported, forced_win32_error};
use super::root::is_name_surrogate;
use super::{
    nt_open_reparse, nt_open_self, nt_open_shared, Reparse, WinDir, ERROR_DIRECTORY, FILE_OPEN,
    SHARE_ALL,
};
use crate::backend::{Unlinked, WorkspaceRefusal};
use windows_sys::Wdk::Storage::FileSystem::{
    RtlSetProcessPlaceholderCompatibilityMode, FILE_DIRECTORY_FILE, FILE_SYNCHRONOUS_IO_NONALERT,
};

/// What the handle a removal holds is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// A regular file (or a file whose attributes say nothing else).
    File,
    /// A reparse point that names another place: a junction, a symbolic
    /// link, a mount point, an LX symlink. Removed as the link it is.
    Link,
    /// A directory that is not a link.
    Directory,
}

/// FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: the
/// content is not on this disk. Only a filter sets them, and it need not show
/// a reparse tag with them.
const RECALL: u32 = 0x0004_0000 | 0x0040_0000;

/// Windows can hide from a program that a file is a cloud placeholder (it then
/// looks like any other), depending on what it takes the program for. From
/// here on this process is shown them. Called before a workspace removal, or a
/// look at what one would do, opens anything; no other command calls it, so
/// what they see of a tree is what it was.
pub(super) fn see_placeholders() {
    /// PHCM_EXPOSE_PLACEHOLDERS (ntifs.h).
    const EXPOSE_PLACEHOLDERS: i8 = 2;
    // Safety: takes a value and changes only this process's own setting.
    unsafe { RtlSetProcessPlaceholderCompatibilityMode(EXPOSE_PLACEHOLDERS) };
}

/// The attributes and reparse tag of the entry `file` is open on.
pub(super) fn attribute_tag(file: &File) -> io::Result<(u32, u32)> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO {
        FileAttributes: 0,
        ReparseTag: 0,
    };
    // Safety: `info` is a writable FILE_ATTRIBUTE_TAG_INFO of the size passed;
    // the caller holds the handle.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as HANDLE,
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        checkpoint_format::seam::recalled_for_test(info.FileAttributes),
        info.ReparseTag,
    ))
}

/// What `file` is, or the refusal of a reparse point that is not a link, and
/// of any other entry whose content is elsewhere.
fn kind_of(file: &File) -> io::Result<Kind> {
    let (attributes, tag) = attribute_tag(file)?;
    kind_from(attributes, tag)
}

pub(super) fn kind_from(attributes: u32, tag: u32) -> io::Result<Kind> {
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        if is_name_surrogate(tag) {
            return Ok(Kind::Link);
        }
        return Err(WorkspaceRefusal::ReparseTag(tag).into_io());
    }
    if attributes & RECALL != 0 {
        return Err(WorkspaceRefusal::ReparseTag(0).into_io());
    }
    if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Ok(Kind::Directory);
    }
    Ok(Kind::File)
}

/// Mark `file` deleted the way a workspace removal must: POSIX semantics
/// (the name goes at once) and ignoring the read-only attribute. No legacy
/// fallback: a volume that does not know the extended call is refused.
fn mark_deleted(file: &File) -> io::Result<()> {
    let extended = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE
            | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
            | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    let result = match forced_win32_error("posix-unlink") {
        Some(code) => Err(io::Error::from_raw_os_error(code)),
        // The delete breaks a read-handle lease on the entry, and waits for
        // the program that has it (measured).
        None => super::bounded(|| {
            // Safety: `extended` is a live struct of the declared size and
            // `file` owns a valid handle with DELETE access for the call.
            let ok = unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle() as HANDLE,
                    FileDispositionInfoEx,
                    (&raw const extended).cast(),
                    size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
                )
            };
            if ok != 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }),
    };
    match result {
        Err(error) if extended_unsupported(error.raw_os_error()) => {
            Err(WorkspaceRefusal::DeleteSemantics(error.raw_os_error().unwrap_or(0)).into_io())
        }
        other => other,
    }
}

/// The named data streams of the entry `file` is open on, other than the
/// unnamed one and `Zone.Identifier` (which the browser that downloaded a
/// file adds). A directory or file without any answers none.
pub(super) fn named_streams(file: &File) -> io::Result<Vec<String>> {
    Ok(unsaved(stream_names(file)?))
}

impl WinDir {
    /// [`named_streams`] of this directory itself.
    pub(crate) fn unsaved_streams(&self) -> io::Result<Vec<String>> {
        named_streams(&self.file)
    }

    /// [`named_streams`] of the entry `name` itself (a link is not followed).
    pub(crate) fn entry_unsaved_streams(&self, name: &OsStr) -> io::Result<Vec<String>> {
        let file = nt_open_reparse(
            self.raw(),
            name,
            FILE_READ_ATTRIBUTES,
            FILE_OPEN,
            0,
            Reparse::OpenTheLink,
        )?;
        named_streams(&file)
    }
}

/// Every data stream of the entry `file` is open on, the unnamed one
/// included, each as the kernel spells it (`:name:$DATA`).
pub(super) fn stream_names(file: &File) -> io::Result<Vec<Vec<u16>>> {
    let mut buffer = vec![0u64; 512];
    loop {
        // Safety: `buffer` is a live, 8-aligned allocation of the size passed.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle() as HANDLE,
                FileStreamInfo,
                buffer.as_mut_ptr().cast(),
                (buffer.len() * 8) as u32,
            )
        };
        if ok != 0 {
            break;
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            // ERROR_HANDLE_EOF: no stream at all (a directory without any).
            Some(38) => return Ok(Vec::new()),
            // ERROR_MORE_DATA: grow, within reason (a name is at most 255
            // units, so even thousands of streams fit well under 16 MiB).
            Some(234) if buffer.len() < (16 << 20) / 8 => {
                let grown = buffer.len() * 4;
                buffer = vec![0u64; grown];
            }
            _ => return Err(error),
        }
    }
    // Safety: the buffer consists of initialized u64s.
    let bytes =
        unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), buffer.len() * 8) };
    parse_streams(bytes)
}

/// FILE_STREAM_INFO records: NextEntryOffset (u32), StreamNameLength (u32,
/// bytes), StreamSize (i64), StreamAllocationSize (i64), StreamName (UTF-16).
fn parse_streams(bytes: &[u8]) -> io::Result<Vec<Vec<u16>>> {
    let malformed = || io::Error::new(io::ErrorKind::InvalidData, "malformed stream information");
    let mut out = Vec::new();
    let mut at = 0usize;
    loop {
        let name_at = at.checked_add(24).ok_or_else(malformed)?;
        let header = bytes.get(at..name_at).ok_or_else(malformed)?;
        let next = u32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
        let len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
        // Success with nothing written (a filter that answers so instead of
        // ERROR_HANDLE_EOF): no stream. A stream always has a name.
        if at == 0 && next == 0 && len == 0 {
            return Ok(out);
        }
        // UTF-16: an odd length is not a name.
        if !len.is_multiple_of(2) {
            return Err(malformed());
        }
        let end = name_at.checked_add(len).ok_or_else(malformed)?;
        let name = bytes.get(name_at..end).ok_or_else(malformed)?;
        let units: Vec<u16> = name
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        out.push(units);
        if next == 0 {
            return Ok(out);
        }
        at = at.checked_add(next).ok_or_else(malformed)?;
    }
}

/// The streams a removal loses that no checkpoint holds.
fn unsaved(streams: Vec<Vec<u16>>) -> Vec<String> {
    streams
        .iter()
        .map(|units| String::from_utf16_lossy(units))
        .filter(|name| !is_unsaved_stream_exempt(name))
        .collect()
}

/// The unnamed data stream (`::$DATA`) is the file's content; the
/// `Zone.Identifier` stream is the mark of the web a download carries, and
/// losing it loses nothing of the user's (DESIGN B6e). Compared without case.
fn is_unsaved_stream_exempt(name: &str) -> bool {
    name.eq_ignore_ascii_case("::$DATA") || name.eq_ignore_ascii_case(":Zone.Identifier:$DATA")
}

/// Delete the entry `file` is open on (it has DELETE access), after its kind
/// was read from that very handle: a regular file or a link, never a
/// directory or a reparse point that is not a link.
fn unlink(file: &File, kind: Kind) -> io::Result<Unlinked> {
    if kind == Kind::Directory {
        return Err(io::Error::from_raw_os_error(ERROR_DIRECTORY));
    }
    let named_streams = if kind == Kind::File {
        named_streams(file)?.len() as u32
    } else {
        0
    };
    mark_deleted(file)?;
    Ok(Unlinked { named_streams })
}

/// The workspace form of `remove_file`: see the module docs.
pub(super) fn remove_file(dir: &WinDir, name: &OsStr) -> io::Result<Unlinked> {
    see_placeholders();
    let open = |share| {
        nt_open_shared(
            dir.raw(),
            name,
            DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_OPEN,
            FILE_SYNCHRONOUS_IO_NONALERT,
            Reparse::OpenTheLink,
            share,
        )
    };
    match open(FILE_SHARE_READ | FILE_SHARE_DELETE) {
        Ok(file) => unlink(&file, kind_of(&file)?),
        // ERROR_SHARING_VIOLATION: another handle writes. Only a link may go
        // through a handle that lets it, and the kind is read from that
        // handle, so a file swapped in under the name is not the one deleted.
        Err(denied) if denied.raw_os_error() == Some(32) => {
            let file = open(SHARE_ALL)?;
            match kind_of(&file)? {
                Kind::Link => unlink(&file, Kind::Link),
                _ => Err(denied),
            }
        }
        Err(e) => Err(e),
    }
}

/// The workspace form of `remove_opened_file`: `opened` came from
/// `open_file_for_removal` (writers already kept out) or
/// `open_entry_for_removal` (a link), both after `begin_workspace_removal`.
/// Its kind is read again from it.
pub(super) fn remove_opened_file(opened: &File) -> io::Result<Unlinked> {
    unlink(opened, kind_of(opened)?)
}

/// The workspace form of `remove_dir`: an EMPTY directory, read-only or not;
/// one carrying a reparse point that is not a link is refused.
pub(super) fn remove_dir(dir: &WinDir, name: &OsStr) -> io::Result<Unlinked> {
    remove_dir_if(dir, name, 0, |_| Ok(()))
}

/// [`remove_dir`] for a directory that is still private (`private_dir`),
/// asked of the handle that deletes it.
pub(super) fn remove_private_dir(dir: &WinDir, name: &OsStr) -> io::Result<Unlinked> {
    remove_dir_if(dir, name, READ_CONTROL, super::private_dir::check_opened)
}

impl WinDir {
    pub(crate) fn remove_private_dir(&self, name: &OsStr) -> io::Result<()> {
        remove_private_dir(self, name).map(drop)
    }
}

fn remove_dir_if(
    dir: &WinDir,
    name: &OsStr,
    access: FILE_ACCESS_RIGHTS,
    may: impl Fn(&File) -> io::Result<()>,
) -> io::Result<Unlinked> {
    see_placeholders();
    let file = nt_open_reparse(
        dir.raw(),
        name,
        DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE | access,
        FILE_OPEN,
        FILE_DIRECTORY_FILE,
        Reparse::NoFollow,
    )?;
    if kind_of(&file)? != Kind::Directory {
        return Err(io::Error::from_raw_os_error(ERROR_DIRECTORY));
    }
    may(&file)?;
    let named_streams = named_streams(&file)?.len() as u32;
    mark_deleted(&file)?;
    Ok(Unlinked { named_streams })
}

/// May a workspace removal empty the directory `dir` holds? Not when it is a
/// reparse point that is not a link or is a placeholder in another way (a
/// cloud folder), or compares names exactly.
pub(super) fn check_dir(dir: &WinDir) -> io::Result<()> {
    see_placeholders();
    // `dir` may have been opened before this process was shown placeholders;
    // a handle opened now was not.
    kind_of(&nt_open_self(dir.raw(), FILE_READ_ATTRIBUTES, 0)?)?;
    if super::volume::case_sensitive(&dir.file)? {
        return Err(WorkspaceRefusal::CaseSensitive.into_io());
    }
    Ok(())
}

/// [`check_dir`] for the top of a workspace removal, plus what only the top
/// needs asking: a local fixed NTFS volume (B12), and no cloud files sync
/// root at or above it (D9), asked of the filter, the registered roots and
/// every ancestor's attributes exactly as `ws new` asks it.
pub(super) fn check_root(dir: &WinDir) -> io::Result<()> {
    check_dir(dir)?;
    let volume = super::volume::volume_facts(&dir.file)?;
    if let Some(why) = super::volume::unsupported_volume(&volume) {
        return Err(WorkspaceRefusal::Volume(why).into_io());
    }
    if let Some(why) = super::volume::cloud_sync(&dir.file)? {
        return Err(WorkspaceRefusal::CloudSync(why).into_io());
    }
    Ok(())
}

/// B9: flush the directory `dir` holds. NTFS flushes a directory only
/// through a handle with write access to it, so a fresh handle is opened
/// relative to the held one (no path) with `FILE_ADD_FILE`, which a standard
/// user has on a directory they write in, read-only attribute or not
/// (measured, DESIGN 1.6). `Ok(false)` on a volume other than NTFS, and when
/// the access is denied (a directory this user cannot add to was not written
/// by this user either): nothing was flushed, and the caller is told so.
pub(super) fn sync_dir(dir: &WinDir) -> io::Result<bool> {
    if super::volume::volume_facts(&dir.file)?.filesystem != "NTFS" {
        return Ok(false);
    }
    let writable = match nt_open_self(
        dir.raw(),
        FILE_ADD_FILE | SYNCHRONIZE,
        FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
    ) {
        Ok(file) => file,
        Err(e) if e.raw_os_error() == Some(5) => return Ok(false),
        Err(e) => return Err(e),
    };
    crate::barriers::directory();
    // Safety: the handle is live and has write access to the directory.
    if unsafe { FlushFileBuffers(writable.as_raw_handle() as HANDLE) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(next: u32, name: &str) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let mut out = Vec::new();
        out.extend_from_slice(&next.to_le_bytes());
        out.extend_from_slice(&((units.len() * 2) as u32).to_le_bytes());
        out.extend_from_slice(&[0u8; 16]);
        for unit in units {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        while out.len() % 8 != 0 {
            out.push(0);
        }
        out
    }

    #[test]
    fn the_content_and_the_mark_of_the_web_are_not_counted_as_unsaved_streams() {
        let mut bytes = Vec::new();
        let first = record(0, "::$DATA");
        let second = record(0, ":zone.identifier:$DATA");
        let third = record(0, ":side:$DATA");
        let mut a = first.clone();
        a[0..4].copy_from_slice(&(first.len() as u32).to_le_bytes());
        let mut b = second.clone();
        b[0..4].copy_from_slice(&(second.len() as u32).to_le_bytes());
        bytes.extend(a);
        bytes.extend(b);
        bytes.extend(third);
        let streams = parse_streams(&bytes).unwrap();
        assert_eq!(streams.len(), 3);
        assert_eq!(unsaved(streams), vec![":side:$DATA"]);
    }

    #[test]
    fn a_stream_record_past_its_buffer_is_malformed_not_skipped() {
        let mut bytes = record(0, ":side:$DATA");
        bytes[4..8].copy_from_slice(&4096u32.to_le_bytes());
        assert_eq!(
            parse_streams(&bytes).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn an_odd_name_length_is_malformed_and_an_unwritten_buffer_has_no_stream() {
        let mut odd = record(0, ":side:$DATA");
        odd[4..8].copy_from_slice(&21u32.to_le_bytes());
        assert_eq!(
            parse_streams(&odd).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        // The furthest lengths and offsets do not wrap.
        for field in [0..4, 4..8] {
            let mut far = record(0, ":side:$DATA");
            far[field].copy_from_slice(&0xffff_fffeu32.to_le_bytes());
            assert_eq!(
                parse_streams(&far).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        assert!(parse_streams(&[0u8; 4096]).unwrap().is_empty());
    }

    #[test]
    fn only_a_name_surrogate_is_a_link_and_other_tags_refuse() {
        const REPARSE: u32 = FILE_ATTRIBUTE_REPARSE_POINT;
        const DIR: u32 = FILE_ATTRIBUTE_DIRECTORY;
        // Junction, symbolic link: links, directory or not.
        assert_eq!(kind_from(REPARSE | DIR, 0xa000_0003).unwrap(), Kind::Link);
        assert_eq!(kind_from(REPARSE, 0xa000_000c).unwrap(), Kind::Link);
        // Cloud files (file and folder), WOF, dedup, AF_UNIX: refused.
        for (attributes, tag) in [
            (REPARSE, 0x9000_001a),
            (REPARSE | DIR, 0x9000_601a),
            (REPARSE, 0x8000_0017),
            (REPARSE, 0x8000_0013),
            (REPARSE, 0x8000_0023),
        ] {
            let refused = kind_from(attributes, tag).unwrap_err();
            let marker = refused
                .get_ref()
                .and_then(|e| e.downcast_ref::<WorkspaceRefusal>());
            assert_eq!(marker, Some(&WorkspaceRefusal::ReparseTag(tag)));
        }
        assert_eq!(kind_from(DIR, 0).unwrap(), Kind::Directory);
        assert_eq!(kind_from(0x20, 0).unwrap(), Kind::File);
    }

    /// Only a filter can set these attributes, so no test file has them.
    #[test]
    fn an_entry_whose_content_is_elsewhere_is_refused_without_a_tag_too() {
        const REPARSE: u32 = FILE_ATTRIBUTE_REPARSE_POINT;
        for recall in [0x0004_0000, 0x0040_0000] {
            for ordinary in [0x80, FILE_ATTRIBUTE_DIRECTORY] {
                let refused = kind_from(ordinary | recall, 0).unwrap_err();
                let refused = refused.get_ref().unwrap();
                assert!(refused.downcast_ref::<WorkspaceRefusal>().is_some());
            }
            // A link is what it names, wherever that is.
            let link = kind_from(REPARSE | recall, 0xa000_000c).unwrap();
            assert_eq!(link, Kind::Link);
        }
    }
}
