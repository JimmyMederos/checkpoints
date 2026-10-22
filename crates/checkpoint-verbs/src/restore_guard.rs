//! THE RESTORE GUARD: at most one restore touches a store's restore record at a
//! time, and a record on disk can be told apart from a restore that is running.
//!
//! The store lock is not held across a restore (it cannot be: the rescue, the
//! pointer move and the executor each take it for themselves), so nothing used
//! to stop a second `ckpt` from starting a restore, or `--continue`, while the
//! first was still working, and a record left by a restore that is still
//! running looked exactly like one left by a restore that died. Both are what
//! `--continue` and `--abort` must be able to rule out before they plan
//! anything.
//!
//! The guard is an OS advisory lock (`flock` on Unix, `LockFileEx` on Windows,
//! through `File::try_lock`) on `<store>/restore/restore.guard`, a file that is
//! never renamed or removed. The kernel releases it when its holder exits,
//! however it exits, so no stale guard exists and nothing needs reclaiming.
//! It is taken without waiting: a second restore is refused, not queued.
//!
//! A restore holds it EXCLUSIVELY. A command that saves a tree or moves a head
//! holds it SHARED for the whole of its operation (PR #4 review 1, R8), so a
//! restore cannot begin in the middle of a capture and put half of one
//! checkpoint into the save; any number of those commands, and any number of
//! dry runs, can hold it at once, and only a restore excludes them (and they a
//! restore). A dry run or a look takes it shared for an instant: two of them
//! never refuse each other.
//!
//! Lock order: the guard is taken first and the store lock (`with_lock`, inside
//! the rescue and the pointer move) after it, never the other way round.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

const GUARD_FILE: &str = "restore.guard";

/// Held for as long as a restore (or `--continue` / `--abort`) is working.
#[derive(Debug)]
pub struct RestoreGuard {
    _file: File,
}

/// Held for as long as a command that saves a tree or moves a head is working:
/// no restore can start while it is. Dropping it (or the process ending)
/// releases it.
#[derive(Debug)]
pub struct SharedRestoreGuard {
    _file: File,
}

fn guard_path(store_root: &Path) -> PathBuf {
    store_root.join("restore").join(GUARD_FILE)
}

fn running(path: &Path) -> CheckpointError {
    refusal(
        "restore/another-restore-running",
        format!(
            "another ckpt command is using this store in a way that excludes this one right now \
             (a restore, or a save or head change that must not run beside one; it holds {}); it \
             has not finished, so it is not an interrupted restore. Nothing was changed. Wait \
             for it to finish and run this again",
            path.display()
        ),
        JsonObject::from([
            ("guard", JsonValue::from(path.display().to_string())),
            ("retryable", JsonValue::Bool(true)),
        ]),
    )
}

fn open(store_root: &Path) -> Result<(File, PathBuf), CheckpointError> {
    let path = guard_path(store_root);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| unusable(&path, &e))?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| unusable(&path, &e))?;
    Ok((file, path))
}

fn unusable(path: &Path, error: &std::io::Error) -> CheckpointError {
    refusal(
        "restore/guard-unusable",
        format!(
            "the restore guard {} cannot be opened or locked ({error}), so ckpt cannot tell \
             whether a restore is running; nothing was changed",
            path.display()
        ),
        JsonObject::from([("guard", JsonValue::from(path.display().to_string()))]),
    )
}

impl RestoreGuard {
    /// Take the guard, or refuse `restore/another-restore-running`.
    pub fn acquire(store_root: &Path) -> Result<Self, CheckpointError> {
        let (file, path) = open(store_root)?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(TryLockError::WouldBlock) => Err(running(&path)),
            Err(TryLockError::Error(error)) => Err(unusable(&path, &error)),
        }
    }

    /// Take the guard SHARED for the whole of a save or head operation, or
    /// refuse `restore/another-restore-running` if a restore holds it. Creates
    /// the guard file: without it a restore that begins afterwards would have
    /// nothing to exclude this operation with.
    pub fn acquire_shared(store_root: &Path) -> Result<SharedRestoreGuard, CheckpointError> {
        let (file, path) = open(store_root)?;
        match file.try_lock_shared() {
            Ok(()) => Ok(SharedRestoreGuard { _file: file }),
            Err(TryLockError::WouldBlock) => Err(running(&path)),
            Err(TryLockError::Error(error)) => Err(unusable(&path, &error)),
        }
    }

    /// Ask whether a restore is running, without holding anything afterwards:
    /// for the commands that only look (`--dry-run`). SHARED, so two looks (or
    /// a look and a save) never refuse each other; only a restore does.
    pub fn probe(store_root: &Path) -> Result<(), CheckpointError> {
        let path = guard_path(store_root);
        // A guard file that was never created was never taken: nothing is
        // running, and a look must not leave a file behind.
        let file = match OpenOptions::new().write(true).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(unusable(&path, &e)),
        };
        match file.try_lock_shared() {
            Ok(()) => Ok(()),
            Err(TryLockError::WouldBlock) => Err(running(&path)),
            Err(TryLockError::Error(error)) => Err(unusable(&path, &error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ckpt-guard-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_second_holder_is_refused_and_the_guard_is_released_on_drop() {
        let root = store("hold");
        // Nothing has ever taken it: a look finds nothing running and leaves
        // no file behind.
        RestoreGuard::probe(&root).unwrap();
        assert!(!guard_path(&root).exists());

        let first = RestoreGuard::acquire(&root).unwrap();
        for attempt in [
            RestoreGuard::acquire(&root).map(drop),
            RestoreGuard::probe(&root),
        ] {
            let err = attempt.unwrap_err();
            assert_eq!(err.code, "restore/another-restore-running");
        }
        assert_eq!(
            RestoreGuard::acquire_shared(&root).unwrap_err().code,
            "restore/another-restore-running"
        );
        drop(first);
        RestoreGuard::probe(&root).unwrap();
        drop(RestoreGuard::acquire(&root).unwrap());
    }

    /// Looks and saves share the guard; only a restore excludes them, and a
    /// holder of the shared guard excludes a restore until it is dropped.
    #[test]
    fn shared_holders_and_probes_coexist_and_exclude_only_a_restore() {
        let root = store("shared");
        let save_a = RestoreGuard::acquire_shared(&root).unwrap();
        let save_b = RestoreGuard::acquire_shared(&root).unwrap();
        // Any number of looks beside them.
        RestoreGuard::probe(&root).unwrap();
        RestoreGuard::probe(&root).unwrap();
        // A restore may not start while either is working.
        assert_eq!(
            RestoreGuard::acquire(&root).unwrap_err().code,
            "restore/another-restore-running"
        );
        drop(save_a);
        assert!(RestoreGuard::acquire(&root).is_err());
        drop(save_b);
        let restore = RestoreGuard::acquire(&root).unwrap();
        assert_eq!(
            RestoreGuard::acquire_shared(&root).unwrap_err().code,
            "restore/another-restore-running"
        );
        drop(restore);
        drop(RestoreGuard::acquire_shared(&root).unwrap());
    }
}
