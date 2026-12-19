//! Creating, writing and flushing the registration's files: every file is
//! created new (never replacing anything) and synced before the directory
//! holding it is published; directories are flushed best effort.

use checkpoint_format::CheckpointError;
use std::path::Path;

use super::fail;

pub(super) fn write_file(path: &Path, text: &[u8]) -> Result<(), String> {
    let file = write_file_unsynced(path, text)?;
    checkpoint_fs::barriers::file();
    file.sync_all().map_err(|e| fail("writing", path, e))
}

/// Create `path` (never replacing anything) holding `text`, not yet synced:
/// the open file, for [`sync_all_of`].
pub(super) fn write_file_unsynced(path: &Path, text: &[u8]) -> Result<std::fs::File, String> {
    use std::io::Write as _;
    let mut file = checkpoint_fs::wait_limit::bounded(|| {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    })
    .map_err(|e| fail("creating", path, e))?;
    file.write_all(text).map_err(|e| fail("writing", path, e))?;
    Ok(file)
}

/// Sync every file, all at once: a journaling filesystem commits them
/// together instead of once each. Every one is synced (or this fails)
/// before it returns.
pub(super) fn sync_all_of(files: Vec<(std::path::PathBuf, std::fs::File)>) -> Result<(), String> {
    let sync = |(path, file): &(std::path::PathBuf, std::fs::File)| {
        checkpoint_fs::barriers::file();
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
/// either). Through the platform's rooted authority: on Windows a plain
/// `File::open` cannot open a directory, and NTFS flushes one only through a
/// handle with write access to it (HAZARDS W30, DESIGN B9).
pub(super) fn sync_dir(path: &Path) {
    let _ = sync_dir_reporting(path);
}

/// [`sync_dir`], saying whether the directory was flushed (`Ok(false)`: the
/// platform or the volume cannot flush a directory).
pub(super) fn sync_dir_reporting(path: &Path) -> Result<bool, CheckpointError> {
    checkpoint_fs::PlatformRootedDir::open(path)?.sync_held_directory()
}
