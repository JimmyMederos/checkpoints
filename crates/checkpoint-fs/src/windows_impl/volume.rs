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
//! - not inside a Cloud Files sync root such as OneDrive's (D9): deleting a
//!   placeholder there deletes it in the cloud, and reading one downloads it.
//!   A sync root is found by asking the cloud filter
//!   (`CfGetSyncRootInfoByPath`), and, whatever it says, by looking at the
//!   directory and each one above it for a cloud reparse tag or a cloud
//!   file's attributes (a folder made inside a sync root may carry neither).
//!
//! Only the workspace verbs ask. `save` and `diff` read trees wherever they
//! are, OneDrive included (#119).

use std::fs::{File, OpenOptions};
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr;

use windows_sys::Wdk::Storage::FileSystem::{
    FileFsDeviceInformation, NtQueryVolumeInformationFile,
};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::CloudFilters::{CfGetSyncRootInfoByPath, CF_SYNC_ROOT_INFO_BASIC};
use windows_sys::Win32::Storage::FileSystem::{
    FileAttributeTagInfo, FileCaseSensitiveInfo, GetFileInformationByHandleEx,
    GetVolumeInformationByHandleW, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use super::handle_path::handle_path;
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
#[cfg(test)]
pub(super) const NOT_UNDER_SYNC_ROOT: i32 = 0x8007_0186_u32 as i32;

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
    Ok(cloud_sync(path, &dir)?.map(Unadmitted::CloudSync))
}

fn open_dir(path: &Path, link_itself: bool) -> io::Result<File> {
    let flags = FILE_FLAG_BACKUP_SEMANTICS
        | if link_itself {
            FILE_FLAG_OPEN_REPARSE_POINT
        } else {
            0
        };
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
fn case_sensitive(dir: &File) -> io::Result<bool> {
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

/// How `path` (open as `dir`) was seen to be inside a sync root, or `None`.
fn cloud_sync(path: &Path, dir: &File) -> io::Result<Option<String>> {
    if let Some(how) = sync_root_of(path)? {
        return Ok(Some(how));
    }
    // The directory itself and every directory above it, by the path the
    // handle has now (links resolved), each opened as itself.
    let real = handle_path(dir)?;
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

/// What the cloud filter says: `Some` when `path` is under a sync root,
/// `None` when it says it is not, or cannot say (no cloud filter on this
/// Windows): the ancestor walk still looks.
fn sync_root_of(path: &Path) -> io::Result<Option<String>> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut info = 0i64;
    let mut written = 0u32;
    // Safety: `wide` is NUL-terminated; `info` is CF_SYNC_ROOT_BASIC_INFO
    // (one i64), the size passed.
    let result = unsafe {
        CfGetSyncRootInfoByPath(
            wide.as_ptr(),
            CF_SYNC_ROOT_INFO_BASIC,
            (&raw mut info).cast(),
            size_of::<i64>() as u32,
            &mut written,
        )
    };
    // Anything but S_OK (usually NOT_UNDER_SYNC_ROOT) is not a sync root as
    // far as the filter can say.
    Ok((result == 0).then(|| {
        format!(
            "{} is inside a cloud files sync root (OneDrive or another sync client)",
            shown(path)
        )
    }))
}

fn shown(path: &Path) -> String {
    let text = path.display().to_string();
    crate::ntfs::plain_from_verbatim(&text).unwrap_or(text)
}

/// For tests: the cloud filter's raw answer for `path`.
#[cfg(test)]
pub(super) fn sync_root_answer(path: &Path) -> i32 {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut info = 0i64;
    let mut written = 0u32;
    // Safety: as in `sync_root_of`.
    unsafe {
        CfGetSyncRootInfoByPath(
            wide.as_ptr(),
            CF_SYNC_ROOT_INFO_BASIC,
            (&raw mut info).cast(),
            size_of::<i64>() as u32,
            &mut written,
        )
    }
}

#[cfg(test)]
mod tests {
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
    /// root" where the filter runs. Printed for the record either way.
    #[test]
    fn an_ordinary_folder_is_not_a_sync_root() {
        let dir = std::env::temp_dir();
        let answer = sync_root_answer(&dir);
        eprintln!(
            "CfGetSyncRootInfoByPath({}) = {answer:#010x}",
            dir.display()
        );
        assert_ne!(answer, 0);
        if answer != NOT_UNDER_SYNC_ROOT {
            eprintln!("note: the cloud filter gave another answer; the ancestor walk decides");
        }
        assert_eq!(sync_root_of(&dir).unwrap(), None);
    }
}
