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
