use std::fs::{File, OpenOptions};
use std::io;
use std::mem::size_of;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Storage::FileSystem::{
    FileAttributeTagInfo, GetFileInformationByHandleEx, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, SYNCHRONIZE,
};

use super::{ERROR_CANT_RESOLVE_FILENAME, ERROR_DIRECTORY, SHARE_ALL};

pub(super) fn open(path: &Path) -> io::Result<File> {
    // std handles long paths. A normal directory open lets Windows resolve
    // junctions and symlinks in the user-supplied path.
    let file = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE)
        .share_mode(SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let attributes = file.metadata()?.file_attributes();
    if attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(io::Error::from_raw_os_error(ERROR_DIRECTORY));
    }
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        validate_reparse_tag(reparse_tag(&file)?)?;
    }
    Ok(file)
}

fn reparse_tag(file: &File) -> io::Result<u32> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO {
        FileAttributes: 0,
        ReparseTag: 0,
    };
    // Safety: file holds a live handle and info is a writable buffer of
    // the type and size required by FileAttributeTagInfo.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            ptr::from_mut(&mut info).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.ReparseTag)
}

fn validate_reparse_tag(tag: u32) -> io::Result<()> {
    // The SDK's IsReparseTagNameSurrogate tests this bit. A remaining
    // surrogate represents another name. Cloud placeholders and other
    // tags that describe the opened directory itself are allowed.
    const NAME_SURROGATE: u32 = 0x2000_0000;
    if tag & NAME_SURROGATE != 0 {
        return Err(io::Error::from_raw_os_error(ERROR_CANT_RESOLVE_FILENAME));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_cloud_placeholder_tags_and_refuses_unresolved_name_surrogates() {
        const IO_REPARSE_TAG_CLOUD: u32 = 0x9000_001a;
        const IO_REPARSE_TAG_ONEDRIVE: u32 = 0x8000_0021;
        const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xa000_0003;
        const IO_REPARSE_TAG_SYMLINK: u32 = 0xa000_000c;

        for variant in 0..=0xf {
            validate_reparse_tag(IO_REPARSE_TAG_CLOUD | (variant << 12)).unwrap();
        }
        validate_reparse_tag(IO_REPARSE_TAG_ONEDRIVE).unwrap();
        for tag in [IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK] {
            assert_eq!(
                validate_reparse_tag(tag).unwrap_err().raw_os_error(),
                Some(ERROR_CANT_RESOLVE_FILENAME)
            );
        }
    }
}
