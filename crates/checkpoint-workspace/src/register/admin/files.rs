//! Creating, writing and flushing the registration's files: every file is
//! created new (never replacing anything) and synced before the directory
//! holding it is published; directories are flushed best effort.

use std::path::Path;

use super::fail;

pub(super) fn write_file(path: &Path, text: &[u8]) -> Result<(), String> {
    let file = write_file_unsynced(path, text)?;
    file.sync_all().map_err(|e| fail("writing", path, e))
}

/// Create `path` (never replacing anything) holding `text`, not yet synced:
/// the open file, for [`sync_all_of`].
pub(super) fn write_file_unsynced(path: &Path, text: &[u8]) -> Result<std::fs::File, String> {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| fail("creating", path, e))?;
    file.write_all(text).map_err(|e| fail("writing", path, e))?;
    Ok(file)
}

/// Sync every file, all at once: a journaling filesystem commits them
/// together instead of once each. Every one is synced (or this fails)
/// before it returns.
pub(super) fn sync_all_of(files: Vec<(std::path::PathBuf, std::fs::File)>) -> Result<(), String> {
    let sync = |(path, file): &(std::path::PathBuf, std::fs::File)| {
        file.sync_all().map_err(|e| fail("writing", path, e))
    };
    let Some((last, others)) = files.split_last() else {
        return Ok(());
    };
    std::thread::scope(|scope| {
        let synced: Vec<_> = others
            .iter()
            .map(|f| scope.spawn(move || sync(f)))
            .collect();
        // One on this thread; every result is waited for before any is
        // answered.
        let here = sync(last);
        synced
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err("a sync thread panicked".to_string()))
            })
            .chain(std::iter::once(here))
            .collect::<Vec<_>>()
            .into_iter()
            .collect::<Result<(), String>>()
    })
}

/// Flush a directory's entries, best effort (git's own files are not synced
/// either). On Windows `File::open` cannot open a directory (it needs
/// `FILE_FLAG_BACKUP_SEMANTICS`) and NTFS flushes a directory only through a
/// handle with write access to it (`FILE_ADD_FILE`), so the plain open
/// skipped the flush every time (HAZARDS W30).
pub(super) fn sync_dir(path: &Path) {
    if let Ok(dir) = open_dir_for_sync(path) {
        let _ = dir.sync_all();
    }
}

#[cfg(not(windows))]
pub(super) fn open_dir_for_sync(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

#[cfg(windows)]
pub(super) fn open_dir_for_sync(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_ADD_FILE: u32 = 0x0002;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const FILE_SHARE_ALL: u32 = 0x7;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    std::fs::OpenOptions::new()
        .access_mode(FILE_ADD_FILE | SYNCHRONIZE)
        .share_mode(FILE_SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}
