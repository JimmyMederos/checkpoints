//! Strong Windows identities: of a live handle, and of a directory entry
//! itself (a link or junction is not followed).

use super::{nt_open_reparse, Reparse, WinDir, FILE_OPEN, FILE_READ_ATTRIBUTES};
use crate::backend::{HandleIdentity, PublicationIdentity};
use std::{
    ffi::OsStr,
    fs::File,
    io,
    mem::{size_of, zeroed},
    os::windows::io::AsRawHandle,
};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{
    FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
};

/// The full volume serial and 128-bit file id of a live handle.
pub(super) fn id_info(handle: HANDLE) -> io::Result<FILE_ID_INFO> {
    let mut info: FILE_ID_INFO = unsafe { zeroed() };
    // Safety: `info` is a correctly sized live out-param and the caller holds
    // `handle` for the duration of the call.
    if unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

/// The witness of a live handle (R2): the 128-bit file id, which on NTFS is
/// the 64-bit file index `GetFileInformationByHandle` reports (measured on
/// C:, D: and E:), and the 32-bit volume serial, the low half of the 64-bit
/// one (also measured), so identity strings recorded before (`device:inode`)
/// still compare equal on NTFS.
pub(super) fn handle_identity(handle: HANDLE) -> io::Result<HandleIdentity> {
    let info = id_info(handle)?;
    Ok(HandleIdentity {
        device: u64::from(info.VolumeSerialNumber as u32),
        inode: u128::from_le_bytes(info.FileId.Identifier),
    })
}

/// Strong identity of one live Windows handle for publication verification.
pub(crate) fn publication_identity(file: &File) -> io::Result<PublicationIdentity> {
    let info = id_info(file.as_raw_handle() as HANDLE)?;
    Ok(PublicationIdentity {
        volume: info.VolumeSerialNumber,
        file_id: info.FileId.Identifier,
    })
}

/// The entry `name` itself (a link or junction is not followed), opened with
/// the least access there is and full sharing (`nt_open_reparse` shares
/// read, write and delete): neither an ACL that denies reading or writing
/// nor another process's handle can make one file answer as two. The full
/// 128-bit FILE_ID_INFO, never the 64-bit index (not unique on ReFS). An
/// all-zero id is "not proven", never an answer.
pub(super) fn entry_file_id(dir: &WinDir, name: &OsStr) -> io::Result<crate::FileId> {
    let file = nt_open_reparse(
        dir.raw(),
        name,
        FILE_READ_ATTRIBUTES,
        FILE_OPEN,
        0,
        Reparse::OpenTheLink,
    )?;
    crate::backend::proven_entry_id(crate::file_id(&file)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On NTFS the 128-bit id is the 64-bit file index with a zero high
    /// half, and the 32-bit volume serial is the low half of the 64-bit one:
    /// so `HandleIdentity` reads as it did when it came from
    /// `GetFileInformationByHandle`, and identity strings recorded then
    /// still compare equal.
    #[test]
    fn on_ntfs_the_handle_identity_is_the_legacy_index_and_serial() {
        let dir = std::env::temp_dir();
        let file = dir.join(format!("ckpt-identity-{}", std::process::id()));
        std::fs::write(&file, b"x").unwrap();
        let _guard = checkpoint_testdir::TestDir::adopt(&file);
        for path in [&file, &dir] {
            let opened = {
                use std::os::windows::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(0x0200_0000) // FILE_FLAG_BACKUP_SEMANTICS
                    .open(path)
                    .unwrap()
            };
            let handle = opened.as_raw_handle() as HANDLE;
            let legacy = super::super::file_information(handle).unwrap();
            let id = handle_identity(handle).unwrap();
            let index =
                (u128::from(legacy.nFileIndexHigh) << 32) | u128::from(legacy.nFileIndexLow);
            assert_eq!(id.inode, index, "{}", path.display());
            assert_eq!(id.device, u64::from(legacy.dwVolumeSerialNumber));
            let full = id_info(handle).unwrap();
            assert_eq!(full.VolumeSerialNumber & 0xFFFF_FFFF, id.device);
        }
        std::fs::remove_file(&file).unwrap();
    }
}
