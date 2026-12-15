//! Where a workspace may live on Windows (B12, with the owner's D7 and D9).
//!
//! The workspace verbs lean on NTFS: its change journal, its file ids, its
//! hard-link lists (the no-crossing check), and its delete and rename
//! semantics. So a tree is admitted only on a local, fixed NTFS volume:
//!
//! - not a network share or a removable disk (`FILE_REMOTE_DEVICE`,
//!   `FILE_REMOVABLE_MEDIA`, a device type other than a disk);
//! - NTFS, by the volume's own name for its filesystem: ReFS is not tested
//!   yet, and FAT and exFAT keep no journal and no file ids that last;
//! - not a case-sensitive directory (D7): NTFS lets a directory compare names
//!   exactly (`fsutil file setCaseSensitiveInfo`), its new subdirectories
//!   inherit that, and every name comparison here assumes NTFS's usual
//!   case-insensitive one;
//! - not inside a folder a sync client keeps, such as OneDrive's (D9):
//!   deleting a file there deletes it in the cloud, and reading a placeholder
//!   downloads it. Three looks, and any one refuses:
//!   1. the cloud files filter, asked about the open directory
//!      (`CfGetSyncRootInfoByHandle`). Only "not under a sync root" and "no
//!      filter on this volume" (`0x80070186`, `0x80070001`) count as no;
//!      any other answer is "cannot tell";
//!   2. the sync roots registered with Windows, and OneDrive's own folders
//!      (`sync_roots`), compared with the directory's final path;
//!   3. the directory and each one above it, for a cloud reparse tag or a
//!      cloud file's attributes.
//!
//!   No look sees everything: the filter answers only where it is attached,
//!   a folder fully downloaded carries no cloud attribute, a reparse tag is
//!   hidden from a process that has not asked to see placeholders, and
//!   OneDrive with Files On-Demand off registers nothing with Cloud Files
//!   and marks nothing. A sync client that does none of this (one that keeps
//!   plain folders in step and registers nowhere) is not seen.
//!
//! Only the workspace verbs ask. `save` and `diff` read trees wherever they
//! are, OneDrive included (#119).

use std::fs::{File, OpenOptions};
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr;

use windows_sys::Wdk::Storage::FileSystem::{
    FileFsDeviceInformation, NtQueryVolumeInformationFile,
};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::CloudFilters::{
    CfGetSyncRootInfoByHandle, CF_SYNC_ROOT_BASIC_INFO, CF_SYNC_ROOT_INFO_BASIC,
};
use windows_sys::Win32::Storage::FileSystem::{
    FileAttributeTagInfo, FileCaseSensitiveInfo, GetFileInformationByHandleEx,
    GetVolumeInformationByHandleW, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use super::handle_path::handle_path;
use super::sync_roots::{registered_sync_roots, SyncRoot};
use super::SHARE_ALL;

/// `FILE_DEVICE_DISK`.
const DEVICE_DISK: u32 = 7;
/// `FILE_REMOVABLE_MEDIA` and `FILE_REMOTE_DEVICE` device characteristics.
const REMOVABLE_MEDIA: u32 = 0x1;
const REMOTE_DEVICE: u32 = 0x10;
/// `FILE_CS_FLAG_CASE_SENSITIVE_DIR`.
const CASE_SENSITIVE_DIR: u32 = 0x1;
/// The cloud tags are `IO_REPARSE_TAG_CLOUD` (0x9000001A) with any of 16
/// values in bits 12-15; OneDrive's own older tag is 0x80000021.
const CLOUD_TAG: u32 = 0x9000_001A;
const CLOUD_TAG_MASK: u32 = 0xFFFF_0FFF;
const ONEDRIVE_TAG: u32 = 0x8000_0021;
/// What only a cloud (or other hierarchical-storage) file carries: offline,
/// recall on open, pinned, unpinned, recall on data access.
const CLOUD_ATTRIBUTES: u32 = 0x1000 | 0x4_0000 | 0x8_0000 | 0x10_0000 | 0x40_0000;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
/// `HRESULT_FROM_WIN32(ERROR_CLOUD_FILE_NOT_UNDER_SYNC_ROOT)`.
const NOT_UNDER_SYNC_ROOT: i32 = 0x8007_0186_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_INVALID_FUNCTION)`: the cloud files filter is
/// not attached to this volume, so nothing on it is a sync root.
const NO_CLOUD_FILTER: i32 = 0x8007_0001_u32 as i32;

/// What the volume holding a directory says about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeFacts {
    /// The filesystem's own name for itself (`NTFS`, `ReFS`, `exFAT`, ...).
    pub filesystem: String,
    /// `FILE_DEVICE_DISK` is 7; a network filesystem is 0x14.
    pub device_type: u32,
    pub remote: bool,
    pub removable: bool,
}

/// Why a directory is no place for a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unadmitted {
    /// Not a local, fixed NTFS volume; says what it is instead.
    Volume(String),
    /// The directory compares names exactly (D7).
    CaseSensitive,
    /// Inside a Cloud Files sync root (D9); says how it was seen.
    CloudSync(String),
}

/// Is the existing directory `path` a place for a workspace's tree (one
/// created in it, which inherits its case sensitivity)? `Ok(None)`: yes.
/// An error is "cannot tell": the caller refuses.
pub fn workspace_admission(path: &Path) -> io::Result<Option<Unadmitted>> {
    let dir = open_dir(path, false)?;
    let volume = volume_facts(&dir)?;
    if let Some(why) = unsupported_volume(&volume) {
        return Ok(Some(Unadmitted::Volume(why)));
    }
    if case_sensitive(&dir)? {
        return Ok(Some(Unadmitted::CaseSensitive));
    }
    Ok(cloud_sync(&dir)?.map(Unadmitted::CloudSync))
}

fn open_dir(path: &Path, link_itself: bool) -> io::Result<File> {
    let flags = FILE_FLAG_BACKUP_SEMANTICS
        | if link_itself {
            FILE_FLAG_OPEN_REPARSE_POINT
        } else {
            0
        };
    // waits: no, it reads attributes only (the access list would wait).
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(SHARE_ALL)
        .custom_flags(flags)
        .open(path)
}

/// The volume `file` is on, as [`VolumeFacts`] says.
pub fn volume_facts(file: &File) -> io::Result<VolumeFacts> {
    let handle = file.as_raw_handle() as HANDLE;
    // FILE_FS_DEVICE_INFORMATION: DeviceType, Characteristics (u32 each).
    let mut device = [0u32; 2];
    // Safety: `device` and `iosb` are live out-buffers of the sizes passed;
    // the caller holds the handle.
    let status = unsafe {
        let mut iosb: IO_STATUS_BLOCK = zeroed();
        NtQueryVolumeInformationFile(
            handle,
            &mut iosb,
            device.as_mut_ptr().cast(),
            size_of::<[u32; 2]>() as u32,
            FileFsDeviceInformation,
        )
    };
    if status < 0 {
        return Err(super::nt_err(status));
    }
    let mut name = [0u16; 64];
    // Safety: `name` is a live wide buffer of the length passed; every other
    // out-param is optional and null.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            handle,
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let end = name.iter().position(|&u| u == 0).unwrap_or(name.len());
    Ok(VolumeFacts {
        filesystem: String::from_utf16_lossy(&name[..end]),
        device_type: device[0],
        remote: device[1] & REMOTE_DEVICE != 0,
        removable: device[1] & REMOVABLE_MEDIA != 0,
    })
}

/// Why `volume` is not a local fixed NTFS volume, or `None` when it is.
pub(super) fn unsupported_volume(volume: &VolumeFacts) -> Option<String> {
    if volume.remote || volume.device_type != DEVICE_DISK {
        return Some(format!(
            "a network or virtual filesystem ({}, device type {:#x})",
            volume.filesystem, volume.device_type
        ));
    }
    if volume.removable {
        return Some(format!("a removable disk ({})", volume.filesystem));
    }
    if volume.filesystem != "NTFS" {
        return Some(format!(
            "a {} volume (only NTFS is supported for workspaces)",
            volume.filesystem
        ));
    }
    None
}

/// Does the directory `dir` compare names exactly?
pub(super) fn case_sensitive(dir: &File) -> io::Result<bool> {
    let mut flags = 0u32;
    // Safety: FILE_CASE_SENSITIVE_INFO is one u32; `flags` is that out-param.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            dir.as_raw_handle() as HANDLE,
            FileCaseSensitiveInfo,
            (&raw mut flags).cast(),
            size_of::<u32>() as u32,
        )
    };
    if ok != 0 {
        return Ok(flags & CASE_SENSITIVE_DIR != 0);
    }
    let error = io::Error::last_os_error();
    // A Windows or a filesystem without per-directory case sensitivity:
    // ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED, ERROR_INVALID_PARAMETER.
    match error.raw_os_error() {
        Some(1 | 50 | 87) => Ok(false),
        _ => Err(error),
    }
}

/// Is a reparse tag or an attribute set one only a cloud file carries?
pub(super) fn cloud_marks(attributes: u32, tag: u32) -> Option<String> {
    let reparse = attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    if reparse && (tag & CLOUD_TAG_MASK == CLOUD_TAG || tag == ONEDRIVE_TAG) {
        return Some(format!("a cloud files reparse tag ({tag:#010x})"));
    }
    if attributes & CLOUD_ATTRIBUTES != 0 {
        return Some(format!(
            "a cloud or offline file's attributes ({:#x})",
            attributes & CLOUD_ATTRIBUTES
        ));
    }
    None
}

fn attribute_tag(file: &File) -> io::Result<(u32, u32)> {
    // Safety: FILE_ATTRIBUTE_TAG_INFO is plain data; the out-param is sized
    // for it and the caller holds the handle.
    let mut info: FILE_ATTRIBUTE_TAG_INFO = unsafe { zeroed() };
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as HANDLE,
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((info.FileAttributes, info.ReparseTag))
}

/// How the open directory `dir` was seen to be inside a sync root, or
/// `None`.
pub(super) fn cloud_sync(dir: &File) -> io::Result<Option<String>> {
    // The path the handle has now (links resolved).
    let real = handle_path(dir)?;
    if sync_root_answer(dir)? {
        return Ok(Some(format!(
            "{} is inside a cloud files sync root (OneDrive or another sync client)",
            shown(&real)
        )));
    }
    if let Some(root) = registered_root_of(&real, &registered_sync_roots()?) {
        return Ok(Some(format!(
            "{} is inside {}, registered as a sync client's folder ({})",
            shown(&real),
            root.path.display(),
            root.by
        )));
    }
    // The directory itself and every directory above it, each opened as
    // itself.
    for at in real.ancestors() {
        if at.file_name().is_none() {
            break;
        }
        let (attributes, tag) = attribute_tag(&open_dir(at, true)?)?;
        if let Some(how) = cloud_marks(attributes, tag) {
            return Ok(Some(format!("{} carries {how}", shown(at))));
        }
    }
    Ok(None)
}

/// The registered root `real` is in, compared as written and as its own
/// real path (the root reached through a link or a short name).
fn registered_root_of<'a>(real: &Path, roots: &'a [SyncRoot]) -> Option<&'a SyncRoot> {
    roots.iter().find(|root| {
        crate::ntfs::path_within(real, &root.path)
            || crate::ntfs::real_path(&root.path)
                .is_ok_and(|resolved| crate::ntfs::path_within(real, &resolved))
    })
}

/// Whether the cloud files filter says `dir` is under a sync root. Only
/// "not under a sync root" and "no filter on this volume" are no; any other
/// answer (access denied, a provider not running, a buffer it wanted
/// larger) is an error: the caller cannot tell, and refuses.
fn sync_root_answer(dir: &File) -> io::Result<bool> {
    filter_says(filter_answer(dir))
}

/// [`sync_root_answer`] for the filter's raw answer.
fn filter_says(answer: i32) -> io::Result<bool> {
    match answer {
        0 => Ok(true),
        NOT_UNDER_SYNC_ROOT | NO_CLOUD_FILTER => Ok(false),
        other => Err(io::Error::other(format!(
            "the cloud files filter could not say whether the folder is in a sync root \
             ({other:#010x})"
        ))),
    }
}

/// The cloud files filter's raw answer for the open directory `dir`.
fn filter_answer(dir: &File) -> i32 {
    // SAFETY: `CF_SYNC_ROOT_BASIC_INFO` is plain data.
    let mut info: CF_SYNC_ROOT_BASIC_INFO = unsafe { zeroed() };
    let mut written = 0u32;
    // SAFETY: the handle is open for the call (it needs read-attributes
    // access, which `open_dir` asks for); `info` is the basic class's
    // struct, the size passed.
    unsafe {
        CfGetSyncRootInfoByHandle(
            dir.as_raw_handle() as HANDLE,
            CF_SYNC_ROOT_INFO_BASIC,
            (&raw mut info).cast(),
            size_of::<CF_SYNC_ROOT_BASIC_INFO>() as u32,
            &mut written,
        )
    }
}

fn shown(path: &Path) -> String {
    let text = path.display().to_string();
    crate::ntfs::plain_from_verbatim(&text).unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn volume(filesystem: &str, device_type: u32, remote: bool, removable: bool) -> VolumeFacts {
        VolumeFacts {
            filesystem: filesystem.to_string(),
            device_type,
            remote,
            removable,
        }
    }

    #[test]
    fn only_a_local_fixed_ntfs_volume_is_admitted() {
        assert_eq!(
            unsupported_volume(&volume("NTFS", DEVICE_DISK, false, false)),
            None
        );
        for (facts, says) in [
            (volume("NTFS", 0x14, true, false), "network"),
            (volume("NTFS", DEVICE_DISK, true, false), "network"),
            (volume("NTFS", DEVICE_DISK, false, true), "removable"),
            (volume("ReFS", DEVICE_DISK, false, false), "ReFS"),
            (volume("exFAT", DEVICE_DISK, false, false), "exFAT"),
            (volume("FAT32", DEVICE_DISK, false, false), "FAT32"),
        ] {
            let why = unsupported_volume(&facts).unwrap();
            assert!(why.contains(says), "{facts:?}: {why}");
        }
    }

    #[test]
    fn cloud_tags_and_attributes_are_seen_and_other_links_are_not() {
        assert_eq!(cloud_marks(0x10, 0), None);
        // A junction and a symbolic link are not cloud files.
        assert_eq!(cloud_marks(0x410, 0xA000_0003), None);
        assert_eq!(cloud_marks(0x410, 0xA000_000C), None);
        // IO_REPARSE_TAG_CLOUD and its sixteen variants, and OneDrive's.
        for tag in [0x9000_001A, 0x9000_101A, 0x9000_F01A, 0x8000_0021] {
            assert!(cloud_marks(0x410, tag).is_some(), "{tag:#x}");
        }
        // A tag without the reparse attribute is no tag.
        assert_eq!(cloud_marks(0x10, 0x9000_001A), None);
        // Offline, recall on open, pinned, unpinned, recall on data access.
        for bit in [0x1000, 0x4_0000, 0x8_0000, 0x10_0000, 0x40_0000] {
            assert!(cloud_marks(0x10 | bit, 0).is_some(), "{bit:#x}");
        }
    }

    /// The cloud filter's answer for an ordinary folder: "not under a sync
    /// root", or "no filter on this volume" (the test machine and, it
    /// seems, CI). Printed for the record.
    #[test]
    fn an_ordinary_folder_is_not_a_sync_root() {
        let path = std::env::temp_dir();
        let dir = open_dir(&path, false).unwrap();
        let answer = filter_answer(&dir);
        eprintln!(
            "CfGetSyncRootInfoByHandle({}) = {answer:#010x}",
            path.display()
        );
        assert!(
            answer == NOT_UNDER_SYNC_ROOT || answer == NO_CLOUD_FILTER,
            "{answer:#010x}"
        );
        assert!(!sync_root_answer(&dir).unwrap());
        assert_eq!(cloud_sync(&dir).unwrap(), None);
    }

    /// Only two answers clear a folder; everything else is a sync root or
    /// "cannot tell".
    #[test]
    fn only_not_a_sync_root_and_no_filter_clear_a_folder() {
        assert!(filter_says(0).unwrap());
        assert!(!filter_says(NOT_UNDER_SYNC_ROOT).unwrap());
        assert!(!filter_says(NO_CLOUD_FILTER).unwrap());
        // Access denied, the provider not running, a buffer too small, a
        // path too long, more data, and the generic failure.
        for answer in [
            0x8007_0005_u32,
            0x8007_016A,
            0x8007_007A,
            0x8007_00CE,
            0x8007_00EA,
            0x8000_4005,
        ] {
            let err = filter_says(answer as i32).unwrap_err();
            assert!(
                err.to_string().contains(&format!("{answer:#010x}")),
                "{err}"
            );
        }
    }

    /// A folder at or under a registered root is in it, however either is
    /// spelled; a sibling whose name merely starts the same is not.
    #[test]
    fn a_registered_root_holds_what_is_under_it() {
        let root = |path: &str| SyncRoot {
            path: PathBuf::from(path),
            by: "test".into(),
        };
        let roots = [root(r"C:\Users\me\OneDrive"), root(r"D:\Sync")];
        for inside in [
            r"\\?\C:\Users\me\OneDrive",
            r"\\?\C:\Users\me\OneDrive\work\w1",
            r"C:\USERS\ME\onedrive\work",
            r"\\?\d:\sync\x",
        ] {
            assert!(
                registered_root_of(Path::new(inside), &roots).is_some(),
                "{inside}"
            );
        }
        for outside in [
            r"\\?\C:\Users\me\OneDrive2",
            r"\\?\C:\Users\me",
            r"\\?\E:\Sync",
        ] {
            assert!(
                registered_root_of(Path::new(outside), &roots).is_none(),
                "{outside}"
            );
        }
    }
}
