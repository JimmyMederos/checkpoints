use super::{nt_open_reparse, Reparse, WinDir, FILE_OPEN, FILE_READ_ATTRIBUTES};
use crate::backend::PublicationIdentity;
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

/// Strong identity of one live Windows handle for publication verification.
pub(crate) fn publication_identity(file: &File) -> io::Result<PublicationIdentity> {
    let mut info: FILE_ID_INFO = unsafe { zeroed() };
    // Safety: `info` is a correctly sized live out-param and `file` owns a
    // valid handle for the duration of the call.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as HANDLE,
            FileIdInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(PublicationIdentity {
        volume: info.VolumeSerialNumber,
        file_id: info.FileId.Identifier,
    })
}

pub(super) fn entry_file_id(dir: &WinDir, name: &OsStr) -> io::Result<crate::FileId> {
    let file = nt_open_reparse(
        dir.raw(),
        name,
        FILE_READ_ATTRIBUTES,
        FILE_OPEN,
        0,
        Reparse::OpenTheLink,
    )?;
    let id = crate::file_id(&file)?;
    if id.0.file_id == [0; 16] {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "entry identity unavailable",
        ));
    }
    Ok(id)
}
