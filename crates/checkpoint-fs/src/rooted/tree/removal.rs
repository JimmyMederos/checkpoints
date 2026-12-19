use std::ffi::OsStr;
use std::io;

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

use crate::backend::{same_file, DirHandle, EntryKind};
use crate::error::{io as io_err, type_mismatch};
use crate::path::validate_rel_path;
use crate::wait_limit::with_reserve;

use super::super::displace::{displace_as, unlink_named, unlink_opened, Displaced, Unlink};
use super::super::{
    hold_existing, is_absent, nofollow_refused, ExistingGuard, Held, RemovalWitness, RootedDir,
    StagedRemoval,
};
use crate::backend::Unlinked;

#[cfg(all(test, unix))]
#[path = "removal_tests.rs"]
mod tests;

impl<D: DirHandle> RootedDir<D> {
    /// Atomically claim a previously absent file through this authority.
    pub fn create_file_exclusive_durable(
        &self,
        rel: &str,
        bytes: &[u8],
    ) -> Result<Option<RemovalWitness>, CheckpointError> {
        use std::io::Write;
        let components = validate_rel_path(rel)?;
        let Some((dir, last)) = self.walk_parent(&components, rel)? else {
            return Err(io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "open exclusive-file parent",
                rel,
            ));
        };
        let mut file = match dir.create_staging(OsStr::new(last)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(None),
            Err(error) => return Err(io_err(error, "claim exclusive file", rel)),
        };
        file.write_all(bytes)
            .map_err(|error| io_err(error, "write exclusive file", rel))?;
        crate::barriers::file();
        file.sync_all()
            .map_err(|error| io_err(error, "sync exclusive file", rel))?;
        dir.sync_dir()
            .map_err(|error| io_err(error, "sync exclusive-file parent", rel))?;
        let metadata = file
            .metadata()
            .map_err(|error| io_err(error, "inspect exclusive file", rel))?;
        let modified = metadata
            .modified()
            .map_err(|error| io_err(error, "read exclusive-file time", rel))?;
        let modified_ms = modified
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64() * 1000.0)
            .unwrap_or_else(|error| -(error.duration().as_secs_f64() * 1000.0));
        let identity = crate::backend::publication_identity(&file)
            .map_err(|error| io_err(error, "witness exclusive file", rel))?;
        Ok(Some(RemovalWitness {
            file,
            identity,
            len: metadata.len(),
            modified_ms,
        }))
    }
    /// Retain a no-follow regular-file handle as deletion authority.
    pub fn witness_regular_file(
        &self,
        rel: &str,
    ) -> Result<Option<RemovalWitness>, CheckpointError> {
        let Some(file) = self.open_regular_file(rel)? else {
            return Ok(None);
        };
        let metadata = file.metadata().map_err(|e| io_err(e, "fstat", rel))?;
        let modified = metadata
            .modified()
            .map_err(|e| io_err(e, "read modification time", rel))?;
        let modified_ms = match modified.duration_since(std::time::UNIX_EPOCH) {
            Ok(duration) => duration.as_secs_f64() * 1000.0,
            Err(_) => {
                -std::time::UNIX_EPOCH
                    .duration_since(modified)
                    .expect("pre-epoch ordering")
                    .as_secs_f64()
                    * 1000.0
            }
        };
        let identity = crate::backend::publication_identity(&file)
            .map_err(|e| io_err(e, "witness file identity", rel))?;
        Ok(Some(RemovalWitness {
            len: metadata.len(),
            modified_ms,
            identity,
            file,
        }))
    }

    /// Re-acquire deletion authority for a file an inventory observed
    /// earlier ([`RemovalWitness::observation`]): open it no-follow now and
    /// require the very same identity, length and modification time. `None`
    /// when the name has vanished; a typed `fs/file-identity-changed`
    /// refusal when it names anything else. Only the returned witness holds
    /// a descriptor, and only until it is dropped.
    pub fn witness_observed(
        &self,
        rel: &str,
        observed: &super::super::FileObservation,
    ) -> Result<Option<RemovalWitness>, CheckpointError> {
        let Some(witness) = self.witness_regular_file(rel)? else {
            return Ok(None);
        };
        if witness.observation() != *observed {
            return Err(checkpoint_format::error::refusal(
                "fs/file-identity-changed",
                format!(
                    "refusing to remove {rel:?}: the final name no longer denotes the                      file that was inventoried"
                ),
                checkpoint_format::JsonObject::from([(
                    "path",
                    checkpoint_format::JsonValue::from(rel),
                )]),
            ));
        }
        Ok(Some(witness))
    }

    /// Atomically move the witnessed canonical file to a caller-declared
    /// durable transition name and verify the moved handle before returning.
    /// On a failure after the rename, restore the witnessed file through the
    /// held parents. If recovery fails, `fs/removal-recovery-failed` names
    /// both paths and reports the staging and recovery errors. Its `moved_back`
    /// detail records whether the reverse rename succeeded.
    /// A crash after this step is recoverable with
    /// [`Self::restore_staged_removal`]; no pathname unlink has occurred.
    pub fn stage_witnessed_removal(
        &self,
        rel: &str,
        staged_rel: &str,
        witness: &RemovalWitness,
    ) -> Result<Option<StagedRemoval>, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let staged_components = validate_rel_path(staged_rel)?;
        let Some((dir, last)) = self.walk_parent(&components, rel)? else {
            return Ok(None);
        };
        let Some((staged_dir, staged_last)) = self.walk_parent(&staged_components, staged_rel)?
        else {
            return Err(io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "open staged-removal parent",
                staged_rel,
            ));
        };
        match staged_dir.symlink_metadata(OsStr::new(staged_last)) {
            Err(error) if is_absent(&error) => {}
            Ok(_) => {
                return Err(checkpoint_format::error::refusal(
                    "fs/removal-transition-exists",
                    format!("refusing to overwrite staged removal {staged_rel:?}"),
                    checkpoint_format::JsonObject::from([(
                        "path",
                        checkpoint_format::JsonValue::from(staged_rel),
                    )]),
                ));
            }
            Err(error) => return Err(io_err(error, "inspect staged removal", staged_rel)),
        }
        let current = match dir.open_file(OsStr::new(last)) {
            Ok(file) => file,
            Err(e) if is_absent(&e) => return Ok(None),
            Err(e) if nofollow_refused(&e) => {
                return Err(type_mismatch(rel, "witnessed regular file", "symlink"));
            }
            Err(e) => return Err(io_err(e, "open for witnessed removal", rel)),
        };
        let current_identity = crate::backend::publication_identity(&current)
            .map_err(|e| io_err(e, "re-witness file identity", rel))?;
        if current_identity != witness.identity {
            return Err(checkpoint_format::error::refusal(
                "fs/file-identity-changed",
                format!(
                    "refusing to remove {rel:?}: the final name no longer denotes the witnessed file"
                ),
                checkpoint_format::JsonObject::from([(
                    "path",
                    checkpoint_format::JsonValue::from(rel),
                )]),
            ));
        }
        let name = OsStr::new(last);
        let staged_name = OsStr::new(staged_last);
        checkpoint_format::seam::pause_point("fs:removal-identity-checked-before-rename");
        dir.rename_noreplace(name, &staged_dir, staged_name)
            .map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    checkpoint_format::error::refusal(
                        "fs/removal-transition-exists",
                        format!("refusing to overwrite staged removal {staged_rel:?}"),
                        checkpoint_format::JsonObject::from([(
                            "path",
                            checkpoint_format::JsonValue::from(staged_rel),
                        )]),
                    )
                } else {
                    io_err(e, "stage witnessed removal", rel)
                }
            })?;
        checkpoint_format::seam::pause_point("fs:removal-renamed-before-verify");
        let verify = || {
            removal_step("sync removal source parent", rel, || dir.sync_dir())?;
            removal_step("sync staged-removal parent", staged_rel, || {
                staged_dir.sync_dir()
            })?;
            let moved = removal_step("verify staged removal", staged_rel, || {
                staged_dir.open_file(staged_name)
            })?;
            let identity = removal_step("re-witness staged removal", staged_rel, || {
                crate::backend::publication_identity(&moved)
            })?;
            if identity != witness.identity {
                return Err(removal_identity_changed(staged_rel));
            }
            Ok(Some(StagedRemoval {
                file: moved,
                identity,
                staged_rel: staged_rel.to_string(),
            }))
        };
        verify().map_err(|error| {
            // The witness still pins the inode. Release the redundant handle
            // so recovery can reopen the staged name even after EMFILE.
            drop(current);
            let (message, recovery, moved_back) = match with_reserve(|| {
                undo_incomplete_removal(
                    &dir,
                    name,
                    rel,
                    &staged_dir,
                    staged_name,
                    staged_rel,
                    witness,
                )
            }) {
                Ok(()) => return error,
                Err(RollbackError::MoveBack(recovery)) => (
                    format!(
                        "could not restore {rel:?} from staged removal {staged_rel:?} \
                         ({recovery}) after staging failed ({error})"
                    ),
                    recovery,
                    false,
                ),
                Err(RollbackError::Sync(recovery)) => (
                    format!(
                        "moved the file back to its original path {rel:?}, but durability \
                         could not be confirmed ({recovery}) after staging failed ({error}). \
                         Rerun the operation to retry."
                    ),
                    recovery,
                    true,
                ),
            };
            refusal(
                "fs/removal-recovery-failed",
                message,
                JsonObject::from([
                    ("path", JsonValue::from(rel)),
                    ("staged", JsonValue::from(staged_rel)),
                    ("stage_error", JsonValue::from(error.code)),
                    ("recovery_error", JsonValue::from(recovery.code)),
                    ("moved_back", JsonValue::Bool(moved_back)),
                ]),
            )
        })
    }

    /// Finish a previously verified transition by atomically swapping a freshly
    /// created, fsynced 0-byte marker inode over the staged name in the same
    /// directory.
    ///
    /// Never calls `set_len(0)` on the staged inode: any hard link created
    /// before or concurrently with removal keeps its bytes intact, and at every
    /// crash point either the staged inode or the 0-byte marker exists at the
    /// staged name.
    pub fn finish_staged_removal(&self, staged: &StagedRemoval) -> Result<(), CheckpointError> {
        let components = validate_rel_path(&staged.staged_rel)?;
        let Some((dir, last)) = self.walk_parent(&components, &staged.staged_rel)? else {
            return Err(io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "open staged-removal parent",
                &staged.staged_rel,
            ));
        };
        let staged_name = OsStr::new(last);
        let current = match dir.open_file(staged_name) {
            Ok(file) => file,
            Err(e) if is_absent(&e) => return Err(removal_identity_changed(&staged.staged_rel)),
            Err(e) if nofollow_refused(&e) => {
                return Err(removal_identity_changed(&staged.staged_rel));
            }
            Err(e) => return Err(io_err(e, "re-witness staged removal", &staged.staged_rel)),
        };
        let expected_id = crate::backend::file_id(&staged.file)
            .map_err(|e| io_err(e, "witness staged marker swap", &staged.staged_rel))?;
        let matches = same_file(&current, &staged.file)
            .map_err(|e| io_err(e, "witness staged marker swap", &staged.staged_rel))?;
        drop(current);
        if !matches {
            return Err(removal_identity_changed(&staged.staged_rel));
        }

        let mut marker = None;
        for _ in 0..16 {
            let candidate = crate::rooted::removal_marker_name(last)?;
            match dir.create_staging(OsStr::new(&candidate)) {
                Ok(file) => {
                    marker = Some((candidate, file));
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io_err(e, "create removal marker", &staged.staged_rel)),
            }
        }
        let (marker_name, marker_file) = marker.ok_or_else(|| {
            io_err(
                io::Error::from(io::ErrorKind::AlreadyExists),
                "create removal marker",
                &staged.staged_rel,
            )
        })?;
        let marker_id = crate::backend::file_id(&marker_file)
            .map_err(|e| io_err(e, "witness removal marker", &staged.staged_rel))?;
        crate::barriers::file();
        let sync_res = marker_file.sync_all();
        drop(marker_file);
        if let Err(e) = sync_res {
            remove_file_if_id(&dir, OsStr::new(&marker_name), marker_id);
            return Err(io_err(e, "sync removal marker", &staged.staged_rel));
        }
        checkpoint_format::seam::crash_point("gc:removal-marker-created-before-swap");
        checkpoint_format::seam::pause_point("fs:removal-before-marker-swap");
        match dir.replace_verified(
            OsStr::new(&marker_name),
            &dir,
            staged_name,
            expected_id,
            marker_id,
        ) {
            Ok(crate::backend::ReplaceVerified::Replaced) => {}
            Ok(crate::backend::ReplaceVerified::IdentityChangedSourceUncertain) => {
                // Rollback failed or a different inode landed at `marker_name`:
                // NEVER unlink `marker_name`; keep it intact and refuse.
                return Err(removal_identity_changed(&staged.staged_rel));
            }
            Ok(
                crate::backend::ReplaceVerified::IdentityChanged
                | crate::backend::ReplaceVerified::TargetAbsent,
            ) => {
                remove_file_if_id(&dir, OsStr::new(&marker_name), marker_id);
                return Err(removal_identity_changed(&staged.staged_rel));
            }
            Err(e) => {
                remove_file_if_id(&dir, OsStr::new(&marker_name), marker_id);
                return Err(io_err(
                    e,
                    "swap verified removal marker",
                    &staged.staged_rel,
                ));
            }
        }
        checkpoint_format::seam::crash_point("gc:removal-marker-swapped-dir-unsynced");
        dir.sync_dir()
            .map_err(|e| io_err(e, "sync removal marker swap", &staged.staged_rel))?;
        Ok(())
    }

    /// Unlink a verified transition without modifying its inode, which may
    /// still be reachable by another hard link.
    pub fn unlink_staged_removal(
        &self,
        staged_rel: &str,
        staged: &StagedRemoval,
    ) -> Result<(), CheckpointError> {
        let components = validate_rel_path(staged_rel)?;
        let Some((dir, last)) = self.walk_parent(&components, staged_rel)? else {
            return Ok(());
        };
        let name = OsStr::new(last);
        // Windows needs a handle with DELETE access that shares writes with
        // the handle already held by the transition.
        #[cfg(windows)]
        let opened = dir.open_entry_for_removal(name);
        #[cfg(not(windows))]
        let opened = dir.open_file_for_removal(name);
        match opened {
            Ok(file) => {
                let matches = same_file(&file, &staged.file)
                    .map_err(|e| io_err(e, "witness staged unlink", staged_rel))?;
                if !matches {
                    return Err(removal_identity_changed(staged_rel));
                }
                dir.remove_opened_file(name, &file)
                    .map_err(|e| io_err(e, "unlink staged removal", staged_rel))?;
            }
            Err(e) if is_absent(&e) => {}
            Err(e) => return Err(io_err(e, "open staged removal for unlink", staged_rel)),
        }
        dir.sync_dir()
            .map_err(|e| io_err(e, "sync staged unlink", staged_rel))?;
        Ok(())
    }

    /// Restore a crash-stranded transition to its canonical name before a
    /// fresh mark. If both names exist, refuse rather than overwrite either.
    pub fn restore_staged_removal(
        &self,
        rel: &str,
        staged_rel: &str,
        staged: &StagedRemoval,
    ) -> Result<bool, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let staged_components = validate_rel_path(staged_rel)?;
        let Some((staged_dir, staged_last)) = self.walk_parent(&staged_components, staged_rel)?
        else {
            return Ok(false);
        };
        match staged_dir.symlink_metadata(OsStr::new(staged_last)) {
            Err(error) if is_absent(&error) => return Ok(false),
            Ok(metadata) if metadata.kind != EntryKind::File => {
                return Err(type_mismatch(
                    staged_rel,
                    "staged regular file",
                    metadata.kind.describe(),
                ));
            }
            Ok(_) => {}
            Err(error) => return Err(io_err(error, "inspect staged removal", staged_rel)),
        }
        let Some((dir, last)) = self.walk_parent(&components, rel)? else {
            return Err(io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "open removal recovery parent",
                rel,
            ));
        };
        match dir.symlink_metadata(OsStr::new(last)) {
            Ok(_) => {
                return Err(checkpoint_format::error::refusal(
                    "fs/removal-recovery-conflict",
                    format!("both {rel:?} and staged removal {staged_rel:?} exist"),
                    checkpoint_format::JsonObject::from([
                        ("path", checkpoint_format::JsonValue::from(rel)),
                        ("staged", checkpoint_format::JsonValue::from(staged_rel)),
                    ]),
                ))
            }
            Err(error) if is_absent(&error) => {}
            Err(error) => return Err(io_err(error, "inspect removal recovery target", rel)),
        }
        staged_dir
            .rename_noreplace(OsStr::new(staged_last), &dir, OsStr::new(last))
            .map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    checkpoint_format::error::refusal(
                        "fs/removal-recovery-conflict",
                        format!("both {rel:?} and staged removal {staged_rel:?} exist"),
                        checkpoint_format::JsonObject::from([
                            ("path", checkpoint_format::JsonValue::from(rel)),
                            ("staged", checkpoint_format::JsonValue::from(staged_rel)),
                        ]),
                    )
                } else {
                    io_err(e, "restore staged removal", rel)
                }
            })?;
        let restored = dir
            .open_file(OsStr::new(last))
            .map_err(|error| io_err(error, "verify restored removal transition", rel))?;
        let identity = crate::backend::publication_identity(&restored)
            .map_err(|error| io_err(error, "witness restored removal transition", rel))?;
        if identity != staged.identity {
            return Err(checkpoint_format::error::refusal(
                "fs/file-identity-changed",
                format!("refusing restored transition {rel:?}: the moved entry changed identity"),
                checkpoint_format::JsonObject::from([(
                    "path",
                    checkpoint_format::JsonValue::from(rel),
                )]),
            ));
        }
        staged_dir
            .sync_dir()
            .map_err(|e| io_err(e, "sync staged-removal recovery source", staged_rel))?;
        dir.sync_dir()
            .map_err(|e| io_err(e, "sync staged-removal recovery target", rel))?;
        Ok(true)
    }

    /// THE UNLINK EFFECT (the materializer's `Effect::Unlink`): remove the entry at `rel` AS THE THING
    /// IT IS. A link is unlinked as a link — the name goes, the target
    /// stays; a special is removed as a special. A DIRECTORY is a typed
    /// refusal: this executor never removes trees recursively. The parent
    /// chain is walked no-follow through authority, so an ancestor swapped
    /// for a link refuses instead of unlinking somewhere else.
    pub fn remove_entry(&self, rel: &str) -> Result<(), CheckpointError> {
        let components = validate_rel_path(rel)?;
        let (dir, last) = self.walk_parent(&components, rel)?.ok_or_else(|| {
            io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "unlink parent",
                rel,
            )
        })?;
        let name = OsStr::new(last);
        match dir.symlink_metadata(name) {
            Ok(meta) => {
                if meta.kind == EntryKind::Dir {
                    return Err(type_mismatch(rel, "file or symlink to unlink", "directory"));
                }
                dir.remove_file(name).map_err(|e| unlink_err(e, rel))
            }
            Err(e) if is_absent(&e) => Ok(()), // gone since verdict (R3)
            Err(e) => Err(io_err(e, "inspect", rel)),
        }
    }

    /// [`Self::remove_entry`] that the kernel refuses to carry across a mount:
    /// every directory of the parent chain is opened with
    /// `RESOLVE_NO_XDEV`, so a path that now runs through a mount point (a
    /// bind mount of the same filesystem included) fails
    /// `fs/mount-boundary` and nothing behind it is unlinked. A platform that
    /// cannot refuse fails `fs/mount-guard-unavailable`.
    pub fn remove_entry_no_xdev(&self, rel: &str) -> Result<(), CheckpointError> {
        let components = validate_rel_path(rel)?;
        let (dir, last) = self.walk_parent_no_xdev(&components, rel)?.ok_or_else(|| {
            io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "unlink parent",
                rel,
            )
        })?;
        let name = OsStr::new(last);
        match dir.symlink_metadata(name) {
            Ok(meta) => {
                if meta.kind == EntryKind::Dir {
                    return Err(type_mismatch(rel, "file or symlink to unlink", "directory"));
                }
                dir.remove_file(name).map_err(|e| unlink_err(e, rel))
            }
            Err(e) if is_absent(&e) => Ok(()),
            Err(e) => Err(io_err(e, "inspect", rel)),
        }
    }

    /// [`Self::remove_entry_no_xdev`] that first shows `guard` what is at the
    /// name, and removes it only if the guard accepts.
    ///
    /// THE ENTRY IS MOVED ASIDE FIRST (`displace.rs`): renamed, without
    /// replacing anything, to a private name in its own directory, and looked
    /// at THERE, through an open handle (a regular file as that handle, a link
    /// with its target). The look is therefore made on an entry nobody can
    /// reach by name, and what is removed is exactly what was looked at; a
    /// program that edits the name in the meantime creates a new file at the
    /// vacant name, which is never touched. A guard that refuses (or any
    /// failure) renames the entry back; if its name has been taken, it is kept
    /// under a `ckpt-recovered-` name that the error names. Windows opens the
    /// handle so that writers are refused for as long as it is held.
    ///
    /// A filesystem that cannot rename without replacing keeps the older
    /// protocol: the entry is opened, shown to the guard, checked to still be
    /// the same file, and unlinked (on Windows by the handle itself); what is
    /// left is the time between that check and `unlinkat`.
    ///
    /// A directory is a typed refusal, as in [`Self::remove_entry`]; an absent
    /// name is shown to the guard as such.
    pub fn remove_entry_no_xdev_guarded(
        &self,
        rel: &str,
        guard: ExistingGuard<'_>,
    ) -> Result<(), CheckpointError> {
        let components = validate_rel_path(rel)?;
        let (dir, last) = self.walk_parent_no_xdev(&components, rel)?.ok_or_else(|| {
            io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "unlink parent",
                rel,
            )
        })?;
        let name = OsStr::new(last);
        match dir.symlink_metadata(name) {
            Ok(meta) if meta.kind == EntryKind::Dir => {
                return Err(type_mismatch(rel, "file or symlink to unlink", "directory"))
            }
            Ok(_) => {}
            Err(e) if is_absent(&e) => return guard(super::super::Existing::Absent),
            Err(e) => return Err(io_err(e, "inspect", rel)),
        }
        removed_after_displace(&dir, name, rel, guard, Unlink::Plain).map(drop)
    }

    /// [`Self::remove_empty_dir`] with the same refusal to cross a mount.
    pub fn remove_empty_dir_no_xdev(&self, rel: &str) -> Result<(), CheckpointError> {
        let components = validate_rel_path(rel)?;
        let (dir, last) = self.walk_parent_no_xdev(&components, rel)?.ok_or_else(|| {
            io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "rmdir parent",
                rel,
            )
        })?;
        dir.remove_dir(OsStr::new(last))
            .map_err(|e| io_err(e, "rmdir", rel))
    }

    /// THE RMDIR EFFECT (the husk pass): remove an EMPTY
    /// directory at `rel`. `remove_dir` cannot remove a non-empty tree —
    /// that kernel refusal IS the guard, so any unexpected survivor leaves
    /// the directory standing and surfaces here as its typed error.
    pub fn remove_empty_dir(&self, rel: &str) -> Result<(), CheckpointError> {
        let components = validate_rel_path(rel)?;
        let (dir, last) = self.walk_parent(&components, rel)?.ok_or_else(|| {
            io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "rmdir parent",
                rel,
            )
        })?;
        dir.remove_dir(OsStr::new(last))
            .map_err(|e| io_err(e, "rmdir", rel))
    }
}

/// Move `name` aside (or hold it, on Windows), show it to `guard`, and
/// unlink it as `how` says: the second half of
/// [`RootedDir::remove_entry_no_xdev_guarded`] and its workspace form.
pub(super) fn removed_after_displace<D: DirHandle>(
    dir: &D,
    name: &OsStr,
    rel: &str,
    guard: ExistingGuard<'_>,
    how: Unlink,
) -> Result<Unlinked, CheckpointError> {
    match displace_as(dir, name, rel, guard, how)? {
        Displaced::Nothing => Ok(Unlinked::default()),
        Displaced::Removed(unlinked) => Ok(unlinked),
        Displaced::Aside(aside) => aside.discard_counted(),
        Displaced::Unsupported => remove_in_place_checked(dir, name, rel, guard, how),
    }
}

fn removal_step<T>(
    op: &'static str,
    path: &str,
    action: impl FnOnce() -> io::Result<T>,
) -> Result<T, CheckpointError> {
    #[cfg(all(test, unix))]
    tests::before_step(op).map_err(|e| io_err(e, op, path))?;
    action().map_err(|e| io_err(e, op, path))
}

fn removal_identity_changed(path: &str) -> CheckpointError {
    refusal(
        "fs/file-identity-changed",
        format!("staged removal {path:?} no longer denotes the witnessed file"),
        JsonObject::from([("path", JsonValue::from(path))]),
    )
}

enum RollbackError {
    MoveBack(CheckpointError),
    Sync(CheckpointError),
}

fn undo_incomplete_removal<D: DirHandle>(
    dir: &D,
    name: &OsStr,
    rel: &str,
    staged_dir: &D,
    staged_name: &OsStr,
    staged_rel: &str,
    witness: &RemovalWitness,
) -> Result<(), RollbackError> {
    // Use a read-only reopen: recovery does not require the write access
    // needed for a StagedRemoval token.
    let moved = staged_dir.open_file(staged_name).map_err(|e| {
        RollbackError::MoveBack(io_err(e, "open staged removal for rollback", staged_rel))
    })?;
    if !same_file(&moved, &witness.file).map_err(|e| {
        RollbackError::MoveBack(io_err(e, "witness staged removal for rollback", staged_rel))
    })? {
        return Err(RollbackError::MoveBack(removal_identity_changed(
            staged_rel,
        )));
    }
    staged_dir
        .rename_noreplace(staged_name, dir, name)
        .map_err(|e| RollbackError::MoveBack(io_err(e, "roll back staged removal", rel)))?;
    let staged_sync = removal_step("sync removal rollback source", staged_rel, || {
        staged_dir.sync_dir()
    });
    let canonical_sync = removal_step("sync removal rollback target", rel, || dir.sync_dir());
    staged_sync
        .and(canonical_sync)
        .map(|_| ())
        .map_err(RollbackError::Sync)
}

/// The protocol for a filesystem that cannot move a name aside: look at the
/// entry through an open handle, and remove it only if the guard accepts. On
/// Windows the removal is of that very handle. Elsewhere there is no unlink by
/// descriptor, so the name is checked to still denote the same file
/// immediately before the unlink.
fn remove_in_place_checked<D: DirHandle>(
    dir: &D,
    name: &OsStr,
    rel: &str,
    guard: ExistingGuard<'_>,
    how: Unlink,
) -> Result<Unlinked, CheckpointError> {
    let held = hold_existing(dir, name, true, rel)?;
    if matches!(held, Held::Directory) {
        return Err(type_mismatch(rel, "file or symlink to unlink", "directory"));
    }
    guard(held.as_existing())?;
    match held {
        Held::Absent | Held::Directory => Ok(Unlinked::default()),
        Held::Link(_, Some(handle)) | Held::Other(Some(handle)) => {
            unlink_opened(dir, name, &handle, how).map_err(|e| io_err(e, "unlink", rel))
        }
        Held::Link(_, None) | Held::Other(None) => {
            unlink_named(dir, name, how).map_err(|e| io_err(e, "unlink", rel))
        }
        Held::File(file) => {
            #[cfg(not(windows))]
            {
                let same = match dir.open_file(name) {
                    Ok(now) => {
                        crate::backend::publication_identity(&now).ok()
                            == crate::backend::publication_identity(&file).ok()
                    }
                    Err(e) if is_absent(&e) => return Ok(Unlinked::default()),
                    Err(_) => false,
                };
                if !same {
                    return Err(checkpoint_format::error::refusal(
                        "fs/file-identity-changed",
                        format!(
                            "refusing to remove {rel:?}: the name no longer denotes the file that was checked"
                        ),
                        checkpoint_format::JsonObject::from([(
                            "path",
                            checkpoint_format::JsonValue::from(rel),
                        )]),
                    ));
                }
            }
            unlink_opened(dir, name, &file, how).map_err(|e| io_err(e, "unlink", rel))
        }
    }
}

/// A failed unlink of an entry the lstat called a file or link. The backend
/// looks at the entry it opened and refuses a directory with the
/// wrong-container code (Windows: a junction is unlinked as a link, a real
/// directory or a cloud placeholder directory is refused), which is the
/// typed mismatch here.
pub(super) fn unlink_err(e: io::Error, rel: &str) -> CheckpointError {
    #[cfg(windows)]
    if e.raw_os_error() == Some(crate::backend::windows_impl::ERROR_DIRECTORY) {
        return type_mismatch(rel, "file or symlink to unlink", "directory");
    }
    io_err(e, "unlink", rel)
}

/// Unlink `(dir, name)` after confirming no-follow that it still denotes
/// `expected_id` as a regular file. Best-effort: any failure leaves the name.
///
/// Where the backend can open the entry itself (`open_entry_for_removal`,
/// Windows), removal is handle-pinned (`remove_opened_file`) with no
/// path-reopen gap. A backend that answers `Unsupported` (the documented
/// default, and every Unix backend) falls back to open → identity check →
/// unlink by name. POSIX has no unlink-by-fd syscall, so a narrow window
/// remains there between the `fstat` identity check and `unlinkat` (narrowed
/// by the private marker or staging name inside a locked store directory).
pub(crate) fn remove_file_if_id<D: DirHandle>(
    dir: &D,
    name: &OsStr,
    expected_id: crate::backend::FileId,
) {
    match dir.open_entry_for_removal(name) {
        Ok(current) => {
            if current
                .metadata()
                .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
                && crate::backend::file_id(&current).ok() == Some(expected_id)
            {
                let _ = dir.remove_opened_file(name, &current);
            }
            return;
        }
        Err(e) if e.kind() == io::ErrorKind::Unsupported => {}
        Err(_) => return,
    }
    let Ok(current) = dir.open_file(name) else {
        return;
    };
    let same = current.metadata().is_ok_and(|m| m.is_file())
        && crate::backend::file_id(&current).ok() == Some(expected_id);
    drop(current);
    if same {
        let _ = dir.remove_file(name);
    }
}
