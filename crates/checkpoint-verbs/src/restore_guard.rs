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
//! A second restore is refused, not queued. A restore waits a while for commands
//! that only save ([`SAVES_WAIT`]): `ckpt protect` saves by itself, and what a
//! person asks for must not fail because of that. Every other take of the guard
//! is without waiting.
//!
//! A restore holds it EXCLUSIVELY. A command that saves a tree or moves a head,
//! and `gc --yes`, holds it SHARED for the whole of its operation (PR #4
//! review 1, R8), so a restore cannot begin in the middle of a capture and put
//! half of one checkpoint into the save, nor be loading what a collection
//! deletes; any number of those commands, and any number of
//! dry runs, can hold it at once, and only a restore excludes them (and they a
//! restore). A dry run or a look takes it shared for an instant: two of them
//! never refuse each other.
//!
//! THE GUARD IS REACHED THROUGH HELD HANDLES, never through an ambient path
//! (docs/HAZARDS.md R19). The store root is opened once; `restore/` is
//! created through it and opened as a child of it without following a link (a
//! symbolic link at `<store>/restore` is refused and nothing is created behind
//! it); `restore.guard` is opened relative to that held `restore/`. A shared
//! hold and a look open `restore/` with the rights to read and traverse only
//! (an ACL that denies creating files there does not wedge them); only
//! creating the guard, and an exclusive hold (whose executor writes the
//! record there), ask for more. A look never creates anything.
//!
//! After the lock is taken it is checked, in this order: `<store>/restore` is
//! opened again from the held store root and must be the held `restore/` (by
//! strong identity: device and inode, the full 128-bit file id on Windows);
//! then the file at `restore.guard` in it must be the file locked. Otherwise
//! the guard is opened and locked again. The holder keeps the `restore/`
//! handle: a command that reads the record while it holds the guard reads it
//! through that handle ([`SharedRestoreGuard::inspect_intent`]), and a restore
//! hands it to the executor ([`RestoreGuard::control`]), which reads and
//! writes every phase of the record through it. The lock and the record are
//! always in one directory, whatever is renamed over the path between.
//!
//! WHAT THE CHECK CANNOT DO. It is made once, after the lock. A `restore/`
//! renamed away (or replaced) AFTER that check splits exclusion: the holder
//! keeps its lock and its record in the directory it holds, wherever that now
//! is, and the next command opens and locks a guard in whatever is at
//! `<store>/restore` then (a link there is refused by every command). The
//! `restore/` opened before the guard is created can be moved out of the store
//! before the create: the empty guard file is then created in that directory,
//! wherever it now is, and the check after the lock sees it is no longer at
//! `<store>/restore` and starts again. Nothing in ckpt renames `restore/`.
//!
//! Lock order: the guard is taken first and the store lock (`with_lock`, inside
//! the rescue and the pointer move) after it, never the other way round.

use std::fs::{File, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{EntryKind, LockOpen, PlatformRootedDir};
use checkpoint_reconcile::{inspect_intent_at, RestoreInspection};

/// The store's restore control directory, which holds the guard and the record.
const CONTROL_DIR: &str = "restore";
const GUARD_FILE: &str = "restore.guard";
const RUNNING: &str = "restore/another-restore-running";

/// The held `<store>/restore/` directory: the guard was locked in it, and the
/// record is read (and, by a restore, written) through it.
struct Control {
    store: PlatformRootedDir,
    dir: PlatformRootedDir,
}

impl std::fmt::Debug for Control {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Control")
            .field("identity", &self.dir.identity())
            .finish()
    }
}

/// How long a restore waits for commands that share the guard to end, unless
/// `--lock-timeout` is shorter.
const SAVES_WAIT: Duration = Duration::from_secs(10);

/// Held for as long as a restore (or `--continue` / `--abort`) is working.
#[derive(Debug)]
pub struct RestoreGuard {
    _file: File,
    control: Control,
}

impl RestoreGuard {
    /// The `restore/` directory this guard was taken in, held: the restore
    /// executor reads and writes the record only through it
    /// (`ExecuteArgs::control`, docs/HAZARDS.md R19).
    pub fn control(&self) -> &PlatformRootedDir {
        &self.control.dir
    }
}

/// Held for as long as a command that saves a tree or moves a head is working:
/// no restore can start while it is. Dropping it (or the process ending)
/// releases it.
#[derive(Debug)]
pub struct SharedRestoreGuard {
    _file: File,
    control: Control,
}

impl SharedRestoreGuard {
    /// The store authority from which the guarded control directory was opened.
    pub fn store(&self) -> &PlatformRootedDir {
        &self.control.store
    }

    /// Read the restore record through the `restore/` directory this guard was
    /// taken in (never by path): what it says is what the held lock stands for.
    pub fn inspect_intent(&self) -> std::io::Result<RestoreInspection> {
        inspect_intent_at(&self.control.dir)
    }
}

fn guard_path(store_root: &Path) -> PathBuf {
    store_root.join(CONTROL_DIR).join(GUARD_FILE)
}

fn running(path: &Path) -> CheckpointError {
    refusal(
        RUNNING,
        format!(
            "another ckpt command is using this store in a way that excludes this one right now \
             (a restore, or a save, a gc or a head change that must not run beside one; it holds \
             {}); it has not finished, so it is not an interrupted restore. Nothing was changed. \
             Wait for it to finish and run this again",
            path.display()
        ),
        JsonObject::from([
            ("guard", JsonValue::from(path.display().to_string())),
            ("retryable", JsonValue::Bool(true)),
        ]),
    )
}

/// What a holder needs the file for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hold {
    Exclusive,
    Shared,
}

/// What a missing `restore/` or guard file means.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Missing {
    /// Create it: a holder needs a guard to exclude later commands with.
    Create,
    /// Nothing was ever taken, so nothing runs: a look leaves nothing behind.
    NothingRuns,
}

/// Open `<store>/restore` as a child of the held `root`, never following a
/// link: for an exclusive hold with every right the executor needs, for
/// anything else (and every check) with the rights to read and traverse only.
fn open_child(root: &PlatformRootedDir, hold: Hold) -> Result<PlatformRootedDir, CheckpointError> {
    match hold {
        Hold::Exclusive => root.open_child_root(CONTROL_DIR),
        Hold::Shared => root.open_child_root_read(CONTROL_DIR),
    }
}

/// `restore/` inside the held `root`, created if it is missing and `missing`
/// says so, and opened as a child of the held root WITHOUT FOLLOWING A LINK:
/// a symbolic link (or a file, or anything else) at `<store>/restore` is
/// refused `restore/guard-unusable`, naming that entry, and nothing is
/// created behind it. `Ok(None)`: it is absent and nothing runs.
fn control_dir(
    root: &PlatformRootedDir,
    store_root: &Path,
    hold: Hold,
    missing: Missing,
) -> Result<Option<Control>, CheckpointError> {
    let path = guard_path(store_root);
    let entry = store_root.join(CONTROL_DIR);
    let at_entry = |e: &dyn std::fmt::Display| unusable(&path, &entry, e);
    let _was_missing = match root.metadata(CONTROL_DIR) {
        Ok(None) if missing == Missing::NothingRuns => return Ok(None),
        Ok(None) => {
            root.ensure_dir_all(CONTROL_DIR).map_err(|e| at_entry(&e))?;
            true
        }
        Ok(Some(meta)) if meta.kind == EntryKind::Dir => false,
        Ok(Some(meta)) => {
            return Err(at_entry(&format!(
                "{} is a {}, not a directory; it is not followed",
                entry.display(),
                meta.kind.describe()
            )))
        }
        Err(e) => return Err(at_entry(&e)),
    };
    let dir = open_child(root, hold).map_err(|e| at_entry(&e))?;
    #[cfg(target_os = "macos")]
    if _was_missing || hold == Hold::Exclusive {
        // An existing name can come from a first guard whose parent sync
        // failed. Recheck it before any exclusive holder relies on it.
        root.sync_held_directory().map_err(|e| at_entry(&e))?;
    }
    Ok(Some(Control {
        store: root.try_clone()?,
        dir,
    }))
}

/// Open the guard file in `control` for `hold`, creating it if it was never
/// created and `missing` says so (`Ok(None)`: it is absent and nothing runs).
///
/// The open mode is the weakest one that works, so that a guard file the user
/// cannot write does not wedge every command:
/// - a SHARED hold and a look only read (`flock`/`LockFileEx` take a shared
///   lock on a read-only handle);
/// - an EXCLUSIVE hold asks for read and write (an exclusive lock on NFS is
///   a byte-range write lock, which the kernel only grants on a handle open
///   for writing) and falls back to read-only when the file is not writable,
///   which is enough everywhere `flock` is the lock (local Unix filesystems,
///   Windows).
///
/// Only creation needs write access to the directory: it goes through a
/// `restore/` opened again from the held root with the right to create, which
/// must be the held one.
/// The guard file is opened relative to the held `restore/`
/// (`RootedDir::open_lock_file`): the final name is NEVER FOLLOWED and
/// creation is exclusive (PR #4 review 3, item 6). A `restore.guard` that is
/// a symbolic link would otherwise be opened through (a link to a file the
/// user owns would be locked and, for a write open, written to) and a
/// dangling link would have its target CREATED by the open that creates the
/// guard. A link, a device (`/dev/null`), a FIFO or a directory at that name
/// is refused (`restore/guard-unusable`) and nothing behind it is touched.
fn open_in(
    root: &PlatformRootedDir,
    control: &Control,
    path: &Path,
    hold: Hold,
    missing: Missing,
    before_create: &mut dyn FnMut(),
) -> Result<Option<File>, CheckpointError> {
    let how = match hold {
        Hold::Shared => LockOpen::Read,
        Hold::Exclusive => LockOpen::ReadWriteOrRead,
    };
    let open = || {
        control
            .dir
            .open_lock_file(GUARD_FILE, how)
            .map_err(|e| unusable(path, path, &e))
    };
    if let Some(file) = open()? {
        return Ok(Some(file));
    }
    if missing == Missing::NothingRuns {
        return Ok(None);
    }
    before_create();
    let creator = root
        .open_child_root(CONTROL_DIR)
        .map_err(|e| unusable(path, path, &e))?;
    if !creator
        .is_same_directory(&control.dir)
        .map_err(|e| unusable(path, path, &e))?
    {
        return Err(unusable(
            path,
            path,
            &"the restore directory was replaced while the guard was being created",
        ));
    }
    // Losing the creation race to another command is fine: whatever is at the
    // name is opened and type-checked next.
    creator
        .create_lock_file(GUARD_FILE)
        .map_err(|e| unusable(path, path, &e))?;
    match open()? {
        Some(file) => Ok(Some(file)),
        None => Err(unusable(path, path, &"it vanished as it was created")),
    }
}

/// [`open_in`] from the store root, calling `before_create` between finding no
/// guard and creating one (a test plants a link there: the window another
/// command could use).
#[cfg(test)]
fn open_with(
    store_root: &Path,
    hold: Hold,
    before_create: &mut dyn FnMut(),
) -> Result<(File, Control), CheckpointError> {
    let path = guard_path(store_root);
    let root = PlatformRootedDir::open(store_root).map_err(|e| unusable(&path, &path, &e))?;
    let control = control_dir(&root, store_root, hold, Missing::Create)?.expect("created");
    let file = open_in(&root, &control, &path, hold, Missing::Create, before_create)?;
    Ok((file.expect("created"), control))
}

/// Is `file`, which is locked, still THE guard? Checked in this order: the
/// directory at `<store>/restore` in the held store root, opened again
/// without following, must be the held `restore/` (strong identity); then the
/// file at `restore.guard` in it (looked at, not followed) must be the locked
/// file. A guard (or a `restore/`) deleted or replaced while it was being
/// locked excludes nobody: the next holder opens the new one and locks that.
fn still_the_guard(root: &PlatformRootedDir, control: &Control, file: &File) -> bool {
    let now = match open_child(root, Hold::Shared) {
        Ok(now) => now,
        Err(_) => return false,
    };
    if !now.is_same_directory(&control.dir).unwrap_or(false) {
        return false;
    }
    match now.open_lock_file(GUARD_FILE, LockOpen::Read) {
        Ok(Some(at_name)) => checkpoint_fs::backend::same_file(file, &at_name).unwrap_or(false),
        _ => false,
    }
}

/// Open the guard and take `hold` of it without waiting, reopening and
/// locking again if the file (or its directory) changed while it was locked.
fn take(store_root: &Path, hold: Hold) -> Result<(File, Control), CheckpointError> {
    let taken = take_with(store_root, hold, Missing::Create, &mut || {})?;
    taken.ok_or_else(|| {
        let path = guard_path(store_root);
        unusable(&path, &path, &"it could not be created")
    })
}

/// [`take`], calling `after_lock` between the lock and the check that the
/// locked file is still the guard (a test deletes the guard there).
/// `Ok(None)`: `missing` is [`Missing::NothingRuns`] and there is no guard.
fn take_with(
    store_root: &Path,
    hold: Hold,
    missing: Missing,
    after_lock: &mut dyn FnMut(),
) -> Result<Option<(File, Control)>, CheckpointError> {
    let path = guard_path(store_root);
    // A guard deleted and recreated over and over while this runs is somebody
    // working against us; say so rather than loop.
    for _ in 0..8 {
        let root = PlatformRootedDir::open(store_root).map_err(|e| unusable(&path, &path, &e))?;
        #[cfg(target_os = "macos")]
        if missing == Missing::Create {
            checkpoint_store::init::require_apfs_store(&root)?;
        }
        let Some(control) = control_dir(&root, store_root, hold, missing)? else {
            return Ok(None);
        };
        let Some(file) = open_in(&root, &control, &path, hold, missing, &mut || {})? else {
            return Ok(None);
        };
        let locked = match hold {
            Hold::Exclusive => file.try_lock(),
            Hold::Shared => file.try_lock_shared(),
        };
        match locked {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(running(&path)),
            Err(TryLockError::Error(error)) => return Err(unusable(&path, &path, &error)),
        }
        after_lock();
        if still_the_guard(&root, &control, &file) {
            return Ok(Some((file, control)));
        }
    }
    Err(unusable(
        &path,
        &path,
        &"the file kept being replaced while it was locked",
    ))
}

/// `restore/guard-unusable` for the guard at `path`, whose remedy names
/// `entry`: the guard file itself, or `<store>/restore` when that is what is
/// wrong (a link or a file where the directory belongs, or a directory that
/// cannot be opened).
fn unusable(path: &Path, entry: &Path, error: &dyn std::fmt::Display) -> CheckpointError {
    let remedy = format!(
        "make {} readable and writable by this user (Linux: `chmod u+rw`; Windows: `attrib -R`), or, \
         if no ckpt command is running, move it aside (rename it; it is recreated empty on the \
         next run). On a network filesystem whose locks are not available, keep the store on a \
         local disk",
        entry.display()
    );
    refusal(
        "restore/guard-unusable",
        format!(
            "the restore guard {} cannot be opened or locked ({error}), so ckpt cannot tell \
             whether a restore is running; nothing was changed. To fix it: {remedy}",
            path.display()
        ),
        JsonObject::from([
            ("guard", JsonValue::from(path.display().to_string())),
            ("recover", JsonValue::from(remedy)),
        ]),
    )
}

impl RestoreGuard {
    /// Take the guard, or refuse `restore/another-restore-running`: at once
    /// when a restore has it, and after a wait when saves do.
    pub fn acquire(store_root: &Path) -> Result<Self, CheckpointError> {
        let limit = checkpoint_store::lock_wait().unwrap_or_default();
        let limit = limit.min(SAVES_WAIT);
        let (began, mut said) = (Instant::now(), false);
        let (file, control) = loop {
            let busy = match take(store_root, Hold::Exclusive) {
                Err(err) if err.code == RUNNING => err,
                taken => break taken?,
            };
            let left = limit.saturating_sub(began.elapsed());
            if left.is_zero() {
                return Err(busy);
            }
            // It can be shared with a save, and not with a restore.
            Self::probe(store_root)?;
            if !said && began.elapsed() > Duration::from_secs(1) {
                said = true;
                let mut stderr = std::io::stderr().lock();
                let _ = writeln!(stderr, "ckpt: waiting for a save in this store to end");
            }
            // Short: a run lets go of it only for an instant between two worktrees.
            std::thread::sleep(left.min(Duration::from_millis(10)));
        };
        Ok(Self {
            _file: file,
            control,
        })
    }

    /// Take the guard SHARED for the whole of a save or head operation, or
    /// refuse `restore/another-restore-running` if a restore holds it. Creates
    /// the guard file: without it a restore that begins afterwards would have
    /// nothing to exclude this operation with.
    pub fn acquire_shared(store_root: &Path) -> Result<SharedRestoreGuard, CheckpointError> {
        let (file, control) = take(store_root, Hold::Shared)?;
        Ok(SharedRestoreGuard {
            _file: file,
            control,
        })
    }

    /// Ask whether a restore is running, without holding anything afterwards:
    /// for the commands that only look (`--dry-run`). SHARED, so two looks (or
    /// a look and a save) never refuse each other; only a restore does.
    ///
    /// It NEVER CREATES anything: a `restore/` or guard file that was never
    /// created (or is gone by the time it is opened) was never taken, so
    /// nothing is running. It goes through the held store root WITHOUT
    /// FOLLOWING, with the rights to read and traverse only: a link (even a
    /// dangling one) or anything but a directory at `restore`, or anything but
    /// a regular file at `restore.guard`, is refused, as a hold would be.
    pub fn probe(store_root: &Path) -> Result<(), CheckpointError> {
        take_with(store_root, Hold::Shared, Missing::NothingRuns, &mut || {}).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(tag: &str) -> checkpoint_testdir::TestDir {
        let dir = std::env::temp_dir().join(format!(
            "ckpt-guard-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        checkpoint_testdir::TestDir::adopt(dir)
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

    /// A guard file deleted (or replaced) while it was being locked excludes
    /// nobody: the next holder would lock a new file. The holder notices and
    /// locks again, on the file that is at the path now.
    #[test]
    fn a_guard_deleted_while_it_was_being_locked_is_locked_again() {
        // The file is deleted, or deleted and a new one put in its place.
        for (hold, recreate) in [
            (Hold::Exclusive, false),
            (Hold::Shared, false),
            (Hold::Exclusive, true),
            (Hold::Shared, true),
        ] {
            let root = store("replaced");
            drop(RestoreGuard::acquire_shared(&root).unwrap());
            let path = guard_path(&root);
            let mut times = 0;
            let (file, _) = take_with(&root, hold, Missing::Create, &mut || {
                times += 1;
                if times == 1 {
                    std::fs::remove_file(&path).unwrap();
                    if recreate {
                        std::fs::write(&path, b"").unwrap();
                    }
                }
            })
            .unwrap()
            .expect("taken");
            assert_eq!(times, 2, "locked again after the first file was removed");
            assert!(
                checkpoint_fs::backend::same_file(&file, &File::open(&path).unwrap()).unwrap(),
                "the lock is on the file that is at the path now"
            );
            // And it excludes: a restore cannot take it while it is held.
            if hold == Hold::Exclusive {
                assert_eq!(
                    RestoreGuard::acquire(&root).unwrap_err().code,
                    "restore/another-restore-running"
                );
            }
        }
    }

    /// A guard file that is replaced every time it is locked is refused, not
    /// looped on.
    #[test]
    fn a_guard_that_keeps_being_replaced_is_refused() {
        let root = store("churn");
        let path = guard_path(&root);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let error = take_with(&root, Hold::Shared, Missing::Create, &mut || {
            let _ = std::fs::remove_file(&path);
        })
        .unwrap_err();
        assert_eq!(error.code, "restore/guard-unusable");
    }

    /// A read-only guard file must not wedge every command: looks and shared
    /// holds only read it, and an exclusive hold falls back to a read handle
    /// (the lock does not need write access where it is `flock` or
    /// `LockFileEx`).
    #[test]
    fn a_read_only_guard_file_still_guards() {
        let root = store("readonly");
        drop(RestoreGuard::acquire(&root).unwrap());
        let path = guard_path(&root);
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions).unwrap();
        // (Running as a user who can write it anyway proves less, never wrong.)
        RestoreGuard::probe(&root).unwrap();
        let shared = RestoreGuard::acquire_shared(&root).unwrap();
        let other = RestoreGuard::acquire_shared(&root).unwrap();
        assert_eq!(
            RestoreGuard::acquire(&root).unwrap_err().code,
            "restore/another-restore-running"
        );
        drop((shared, other));
        let exclusive = RestoreGuard::acquire(&root).unwrap();
        assert_eq!(
            RestoreGuard::acquire_shared(&root).unwrap_err().code,
            "restore/another-restore-running"
        );
        assert_eq!(
            RestoreGuard::probe(&root).unwrap_err().code,
            "restore/another-restore-running"
        );
        drop(exclusive);
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(&path, permissions).unwrap();
    }

    /// `restore/guard-unusable` says how to fix it.
    #[test]
    fn an_unusable_guard_says_what_to_do() {
        let root = store("unusable");
        // `restore` is a file where the directory belongs.
        std::fs::write(root.join("restore"), b"in the way").unwrap();
        for error in [
            RestoreGuard::acquire(&root).map(drop).unwrap_err(),
            RestoreGuard::acquire_shared(&root).map(drop).unwrap_err(),
        ] {
            assert_eq!(error.code, "restore/guard-unusable");
            assert!(error.message.contains("To fix it"), "{}", error.message);
            assert!(error.message.contains("move it aside"), "{}", error.message);
            assert!(error.message.contains("chmod u+rw"), "{}", error.message);
            assert!(error.detail.get("recover").is_some());
        }
    }

    /// What every way of taking or looking at the guard answers when `restore.guard`
    /// is something that must not be opened as a lock file: refused as unusable,
    /// whatever the hold.
    fn assert_refused_as_a_guard(root: &Path) {
        for error in [
            RestoreGuard::acquire(root).map(drop).unwrap_err(),
            RestoreGuard::acquire_shared(root).map(drop).unwrap_err(),
            RestoreGuard::probe(root).unwrap_err(),
        ] {
            assert_eq!(error.code, "restore/guard-unusable", "{}", error.message);
        }
    }

    /// PR #4 review 3, item 6. A dangling link at `restore.guard` used to be
    /// followed by the open that creates the guard, which CREATED ITS TARGET.
    #[cfg(unix)]
    #[test]
    fn a_dangling_link_as_the_guard_is_refused_and_its_target_is_never_created() {
        let root = store("guard-dangling");
        std::fs::create_dir_all(root.join("restore")).unwrap();
        let target = root.join("created-by-the-guard");
        std::os::unix::fs::symlink(&target, guard_path(&root)).unwrap();
        assert_refused_as_a_guard(&root);
        assert!(!target.exists(), "the link's target must not be created");
        assert!(std::fs::symlink_metadata(guard_path(&root))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    /// A link to a file the user owns: not opened, not locked, not written to.
    #[cfg(unix)]
    #[test]
    fn a_link_to_a_file_as_the_guard_is_refused_and_the_file_is_untouched() {
        let root = store("guard-link-file");
        std::fs::create_dir_all(root.join("restore")).unwrap();
        let target = root.join("precious.txt");
        std::fs::write(&target, b"precious").unwrap();
        std::os::unix::fs::symlink(&target, guard_path(&root)).unwrap();
        assert_refused_as_a_guard(&root);
        assert_eq!(std::fs::read(&target).unwrap(), b"precious");
    }

    /// A link to `/dev/null` (a device: opens fine, locks fine, excludes nobody).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_link_to_a_device_as_the_guard_is_refused() {
        let root = store("guard-link-null");
        std::fs::create_dir_all(root.join("restore")).unwrap();
        std::os::unix::fs::symlink("/dev/null", guard_path(&root)).unwrap();
        assert_refused_as_a_guard(&root);
    }

    /// A FIFO is not a lock file, and opening it must not hang.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_fifo_as_the_guard_is_refused_without_waiting() {
        let root = store("guard-fifo");
        std::fs::create_dir_all(root.join("restore")).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            guard_path(&root),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        // On a thread, under a deadline: a lost `O_NONBLOCK` fails here
        // promptly instead of hanging the suite.
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            assert_refused_as_a_guard(&root);
            let _ = done.send(());
        });
        finished
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("opening a FIFO as the guard must not block (or the check failed)");
    }

    /// A directory at the guard's name.
    #[test]
    fn a_directory_as_the_guard_is_refused() {
        let root = store("guard-dir");
        std::fs::create_dir_all(guard_path(&root)).unwrap();
        assert_refused_as_a_guard(&root);
    }

    #[cfg(windows)]
    #[test]
    fn a_dangling_symlink_as_the_guard_is_refused_and_its_target_is_never_created() {
        let root = store("guard-dangling");
        std::fs::create_dir_all(root.join("restore")).unwrap();
        let target = root.join("created-by-the-guard");
        std::os::windows::fs::symlink_file(&target, guard_path(&root)).unwrap();
        assert_refused_as_a_guard(&root);
        assert!(!target.exists(), "the link's target must not be created");
    }

    #[cfg(windows)]
    #[test]
    fn a_symlink_to_a_file_as_the_guard_is_refused_and_the_file_is_untouched() {
        let root = store("guard-link-file");
        std::fs::create_dir_all(root.join("restore")).unwrap();
        let target = root.join("precious.txt");
        std::fs::write(&target, b"precious").unwrap();
        std::os::windows::fs::symlink_file(&target, guard_path(&root)).unwrap();
        assert_refused_as_a_guard(&root);
        assert_eq!(std::fs::read(&target).unwrap(), b"precious");
    }

    #[cfg(windows)]
    #[test]
    fn a_directory_symlink_or_junction_as_the_guard_is_refused() {
        let root = store("guard-link-dir");
        std::fs::create_dir_all(root.join("restore")).unwrap();
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::os::windows::fs::symlink_dir(&elsewhere, guard_path(&root)).unwrap();
        assert_refused_as_a_guard(&root);
        std::fs::remove_dir(guard_path(&root)).unwrap();
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(guard_path(&root))
            .arg(&elsewhere)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
        assert_refused_as_a_guard(&root);
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    /// A link put at the guard between the lock and the identity check is not the
    /// file that was locked, even when it points at it: it is not followed.
    #[test]
    fn a_link_to_the_locked_file_put_at_the_path_is_not_the_guard() {
        let root = store("guard-link-after-lock");
        drop(RestoreGuard::acquire_shared(&root).unwrap());
        let path = guard_path(&root);
        let moved = root.join("moved.guard");
        let error = take_with(&root, Hold::Shared, Missing::Create, &mut || {
            if !moved.exists() {
                std::fs::rename(&path, &moved).unwrap();
                #[cfg(unix)]
                std::os::unix::fs::symlink(&moved, &path).unwrap();
                #[cfg(windows)]
                std::os::windows::fs::symlink_file(&moved, &path).unwrap();
            }
        })
        .unwrap_err();
        assert_eq!(error.code, "restore/guard-unusable", "{}", error.message);
    }

    /// Another command plants a dangling link between "no guard" and "create it":
    /// the create does not follow it, so its target is never created.
    #[test]
    fn a_link_planted_just_before_the_guard_is_created_is_not_followed() {
        let root = store("guard-link-before-create");
        std::fs::create_dir_all(root.join("restore")).unwrap();
        let path = guard_path(&root);
        let target = root.join("created-by-the-guard");
        let error = open_with(&root, Hold::Shared, &mut || {
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &path).unwrap();
            #[cfg(windows)]
            std::os::windows::fs::symlink_file(&target, &path).unwrap();
        })
        .unwrap_err();
        assert_eq!(error.code, "restore/guard-unusable", "{}", error.message);
        assert!(!target.exists(), "the link target must not be created");
    }

    /// R19. `<store>/restore` is a symbolic link to another directory (a
    /// project directory, say): nothing takes or looks at the guard through
    /// it, and nothing is created behind it, even when that directory already
    /// holds a `restore.guard` of its own.
    #[cfg(unix)]
    #[test]
    fn a_linked_restore_directory_is_refused_and_nothing_is_created_behind_it() {
        for planted_guard in [false, true] {
            let root = store("linked-control");
            let elsewhere = store("linked-control-target");
            if planted_guard {
                std::fs::write(elsewhere.join(GUARD_FILE), b"").unwrap();
            }
            std::os::unix::fs::symlink(&elsewhere, root.join(CONTROL_DIR)).unwrap();
            assert_refused_as_a_guard(&root);
            let names: Vec<_> = std::fs::read_dir(&elsewhere)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            let expected: Vec<std::ffi::OsString> = if planted_guard {
                vec![GUARD_FILE.into()]
            } else {
                vec![]
            };
            assert_eq!(names, expected, "nothing created behind the link");
            // The way out names the entry that is wrong, not the guard
            // file behind it.
            let error = RestoreGuard::acquire_shared(&root).unwrap_err();
            let recover = error.detail.get("recover").and_then(|v| v.as_str());
            let entry = root.join(CONTROL_DIR).display().to_string();
            assert!(
                recover.is_some_and(|r| r.contains(&entry) && !r.contains(GUARD_FILE)),
                "{recover:?}"
            );
        }
    }

    /// A look never creates anything, not even when `restore/` exists and
    /// the guard does not (it used to look, then take the creating path).
    #[test]
    fn a_probe_never_creates_the_guard() {
        let root = store("probe-no-create");
        std::fs::create_dir_all(root.join(CONTROL_DIR)).unwrap();
        RestoreGuard::probe(&root).unwrap();
        assert!(!guard_path(&root).exists(), "a look left a guard behind");
        // And one that is removed while it is being locked is not created
        // again either.
        drop(RestoreGuard::acquire_shared(&root).unwrap());
        let path = guard_path(&root);
        let taken = take_with(&root, Hold::Shared, Missing::NothingRuns, &mut || {
            let _ = std::fs::remove_file(&path);
        })
        .unwrap();
        assert!(taken.is_none());
        assert!(!path.exists(), "the look created the guard again");
    }

    /// R19 on Windows: a directory symbolic link or a junction AT `restore`
    /// itself is refused, and nothing is created behind it.
    #[cfg(windows)]
    #[test]
    fn a_directory_symlink_or_junction_as_the_restore_directory_is_refused() {
        let root = store("control-link-dir");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::os::windows::fs::symlink_dir(&elsewhere, root.join(CONTROL_DIR)).unwrap();
        assert_refused_as_a_guard(&root);
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        std::fs::remove_dir(root.join(CONTROL_DIR)).unwrap();
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(root.join(CONTROL_DIR))
            .arg(&elsewhere)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
        assert_refused_as_a_guard(&root);
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    /// A dangling link at `<store>/restore`: its target is never created.
    #[cfg(unix)]
    #[test]
    fn a_dangling_link_as_the_restore_directory_is_refused_and_its_target_is_never_created() {
        let root = store("dangling-control");
        let target = root.join("created-by-the-guard");
        std::os::unix::fs::symlink(&target, root.join(CONTROL_DIR)).unwrap();
        assert_refused_as_a_guard(&root);
        assert!(!target.exists(), "the link's target must not be created");
    }

    /// `restore/` itself is moved away and a new one put in its place while the
    /// guard is being locked: the lock is on a file nobody else will open, so
    /// it is taken again, in the directory that is at `<store>/restore` now.
    // Unix: renaming a directory with handles open in it is what is tested.
    #[cfg(unix)]
    #[test]
    fn a_restore_directory_replaced_while_the_guard_was_being_locked_is_locked_again() {
        let root = store("control-replaced");
        drop(RestoreGuard::acquire_shared(&root).unwrap());
        let control = root.join(CONTROL_DIR);
        let moved = root.join("restore-moved");
        let mut times = 0;
        let (file, held) = take_with(&root, Hold::Exclusive, Missing::Create, &mut || {
            times += 1;
            if times == 1 {
                std::fs::rename(&control, &moved).unwrap();
                std::fs::create_dir(&control).unwrap();
            }
        })
        .unwrap()
        .expect("taken");
        assert_eq!(times, 2, "locked again after restore/ was replaced");
        let now = PlatformRootedDir::open(&control).unwrap();
        assert_eq!(held.dir.identity(), now.identity());
        assert!(
            checkpoint_fs::backend::same_file(&file, &File::open(guard_path(&root)).unwrap())
                .unwrap()
        );
        assert_eq!(
            RestoreGuard::acquire_shared(&root).unwrap_err().code,
            "restore/another-restore-running"
        );
    }

    /// R19. The record is read through the `restore/` the guard was taken in.
    /// Whatever is renamed over `<store>/restore` after the guard is held, the
    /// record read is the one beside the held lock, never one somewhere else.
    // Unix: renaming a directory with handles open in it is what is tested.
    #[cfg(unix)]
    #[test]
    fn the_record_is_read_from_the_directory_the_guard_was_taken_in() {
        let root = store("record-beside-guard");
        let hold = RestoreGuard::acquire_shared(&root).unwrap();
        let control = root.join(CONTROL_DIR);
        let moved = root.join("restore-moved");
        std::fs::rename(&control, &moved).unwrap();
        std::fs::create_dir(&control).unwrap();
        // A record (a torn one) appears at the PATH: not beside the held lock.
        std::fs::write(
            control.join(checkpoint_reconcile::describe::RESTORE_INTENT_FILE),
            b"{ torn",
        )
        .unwrap();
        assert_eq!(hold.inspect_intent().unwrap(), RestoreInspection::None);
        // And one beside the held lock is seen, wherever that directory went.
        std::fs::write(
            moved.join(checkpoint_reconcile::describe::RESTORE_INTENT_FILE),
            b"{ torn",
        )
        .unwrap();
        assert!(matches!(
            hold.inspect_intent().unwrap(),
            RestoreInspection::Unreadable { .. }
        ));
    }
}
