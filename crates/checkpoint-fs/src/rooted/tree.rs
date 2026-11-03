use std::ffi::OsStr;
use std::io::{self};

use checkpoint_format::CheckpointError;

use crate::backend::{DirHandle, EntryKind};
use crate::error::{io as io_err, type_mismatch};
use crate::path::validate_rel_path;

use super::displace::{displace, settle, Displaced, Placement, Waiting};
use super::{
    hold_existing, is_absent, no_xdev_err, nofollow_refused, open_subdir_err, ExistingGuard, Held,
    RemovalWitness, RootedDir, StagedRemoval, SymlinkOutcome, MODE_MASK,
};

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
        observed: &super::FileObservation,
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
        let _keep_witness_alive = &witness.file;
        checkpoint_format::seam::pause_point("fs:removal-identity-checked-before-rename");
        dir.rename_noreplace(OsStr::new(last), &staged_dir, OsStr::new(staged_last))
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
        dir.sync_dir()
            .map_err(|e| io_err(e, "sync removal source parent", rel))?;
        staged_dir
            .sync_dir()
            .map_err(|e| io_err(e, "sync staged-removal parent", staged_rel))?;
        let moved = staged_dir
            .open_file_write(OsStr::new(staged_last))
            .map_err(|e| io_err(e, "verify staged removal", staged_rel))?;
        let moved_identity = crate::backend::publication_identity(&moved)
            .map_err(|e| io_err(e, "re-witness staged removal", staged_rel))?;
        if moved_identity != witness.identity {
            match dir.symlink_metadata(OsStr::new(last)) {
                Ok(_) => {
                    return Err(checkpoint_format::error::refusal(
                    "fs/removal-recovery-conflict",
                    format!(
                        "the canonical name {rel:?} was recreated while a mismatched removal transition remained"
                    ),
                    checkpoint_format::JsonObject::from([
                        ("path", checkpoint_format::JsonValue::from(rel)),
                        ("staged", checkpoint_format::JsonValue::from(staged_rel)),
                    ]),
                ));
                }
                Err(error) if is_absent(&error) => {}
                Err(error) => return Err(io_err(error, "inspect removal rollback", rel)),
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
                        io_err(e, "roll back mismatched removal transition", rel)
                    }
                })?;
            dir.sync_dir()
                .map_err(|e| io_err(e, "sync removal rollback", rel))?;
            return Err(checkpoint_format::error::refusal(
                "fs/file-identity-changed",
                format!("refusing to remove {rel:?}: the renamed entry was not the witnessed file"),
                checkpoint_format::JsonObject::from([(
                    "path",
                    checkpoint_format::JsonValue::from(rel),
                )]),
            ));
        }
        Ok(Some(StagedRemoval {
            file: moved,
            identity: moved_identity,
        }))
    }

    /// Finish a previously verified transition. The staged name lives under
    /// the GC run rather than in the canonical object namespace.
    pub fn finish_staged_removal(&self, staged: &StagedRemoval) -> Result<(), CheckpointError> {
        staged
            .file
            .set_len(0)
            .map_err(|e| io_err(e, "truncate verified removal transition", "gc/removals"))?;
        staged
            .file
            .sync_all()
            .map_err(|e| io_err(e, "sync verified removal transition", "gc/removals"))?;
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

    /// Exclusively create a direct child directory and bind it no-follow.
    /// Any existing name, including an empty directory or symlink, refuses
    /// at the creation syscall. A failure never removes the child: it may
    /// have been populated or replaced by another process. The returned
    /// authority inherits the parent's traversal restrictions.
    ///
    /// Creation and opening are separate syscalls. This does not isolate the
    /// child from an actor allowed to rename entries in its parent; callers
    /// requiring non-clobbering writes must also publish leaves no-replace.
    pub fn create_child_root_exclusive(&self, name: &str) -> Result<RootedDir<D>, CheckpointError> {
        self.create_child_root_exclusive_with_mode(name, 0o777)
    }

    /// [`Self::create_child_root_exclusive`] with the permission bits given
    /// to the creating call (minus the umask; Windows ignores them).
    pub(super) fn create_child_root_exclusive_with_mode(
        &self,
        name: &str,
        mode: u32,
    ) -> Result<RootedDir<D>, CheckpointError> {
        let components = validate_rel_path(name)?;
        if components.len() != 1 {
            return Err(checkpoint_format::error::refusal(
                "fs/path-invalid",
                "exclusive child root name must be a single component",
                checkpoint_format::JsonObject::new(),
            ));
        }
        self.check_not_forbidden(&self.root, name)?;
        self.root
            .create_dir_with_mode(OsStr::new(&components[0]), mode)
            .map_err(|error| io_err(error, "create exclusive child directory", name))?;
        let mut child = if self.no_cross_mounts {
            self.open_child_root_no_xdev(name)?
        } else {
            self.open_child_root(name)?
        };
        self.check_not_forbidden(&child.root, name)?;
        child.forbidden = self.forbidden.clone();
        child.no_cross_mounts = self.no_cross_mounts;
        Ok(child)
    }

    /// Create the directory chain for `rel` (every component a real
    /// directory, type-checked on open).
    /// Each opened or freshly created component is forbidden-identity
    /// checked before the walk descends through it.
    pub fn ensure_dir_all(&self, rel: &str) -> Result<(), CheckpointError> {
        let components = validate_rel_path(rel)?;
        // FAST START: find the DEEPEST EXISTING prefix with one no-follow
        // multi-component open per candidate (longest first), then run the
        // creating loop only over the missing tail. An existing chain costs
        // one open; a new leaf directory costs two. Only taken when no
        // identity is forbidden — forbidden-identity enforcement needs
        // every intermediate handle witnessed, which only the full
        // component loop provides. Any non-absent failure restarts the full
        // loop, which owns the typed error vocabulary.
        let mut start = 0;
        let mut dir = None;
        if self.forbidden.is_empty() && !self.no_cross_mounts {
            let names = as_names(&components);
            for k in (0..=names.len()).rev() {
                match self.root.open_path(&names[..k]) {
                    Ok(found) => {
                        start = k;
                        dir = Some(found);
                        break;
                    }
                    Err(e) if is_absent(&e) => continue,
                    Err(_) => break,
                }
            }
        }
        let mut dir = match dir {
            Some(dir) => dir,
            None => {
                start = 0;
                self.root_handle_clone()?
            }
        };
        for component in &components[start..] {
            let name = OsStr::new(component);
            match self.open_dir_step(&dir, name) {
                Ok(child) => {
                    self.check_not_forbidden(&child, rel)?;
                    dir = child;
                }
                Err(e) if is_absent(&e) => {
                    dir.create_dir(name)
                        .or_else(|e| {
                            // Lost a creation race: re-open, which also
                            // type-checks whatever won the race.
                            if e.kind() == io::ErrorKind::AlreadyExists {
                                Ok(())
                            } else {
                                Err(e)
                            }
                        })
                        .map_err(|e| io_err(e, "create_dir", rel))?;
                    let child = self
                        .open_dir_step(&dir, name)
                        .map_err(|e| self.step_err(e, rel))?;
                    // A component swapped in under the creation race lands
                    // here too: the re-opened child is identity-checked
                    // before anything descends through it.
                    self.check_not_forbidden(&child, rel)?;
                    dir = child;
                }
                Err(e) => return Err(self.step_err(e, rel)),
            }
        }
        Ok(())
    }

    /// One directory open on a walk: plain no-follow, or also refusing to
    /// cross a mount when this authority was told to.
    pub(super) fn open_dir_step(&self, dir: &D, name: &OsStr) -> io::Result<D> {
        if self.no_cross_mounts {
            dir.open_subdir_no_xdev(name)
        } else {
            dir.open_subdir(name)
        }
    }

    /// The typed form of a failed [`Self::open_dir_step`].
    pub(super) fn step_err(&self, e: io::Error, rel: &str) -> CheckpointError {
        if self.no_cross_mounts {
            no_xdev_err(e, rel)
        } else {
            open_subdir_err(e, rel)
        }
    }

    /// Create the symlink `rel` → `target`, under the materializer's
    /// effect discipline: this is the link effect of a reconciliation plan
    /// (`Effect::CreateLink`/`Effect::RewriteLink` in checkpoint-reconcile),
    /// without ever following anything.
    ///
    /// - The parent chain is walked component-by-component through opened
    ///   no-follow handles (C2/C3); a symlink in ANY parent component is a
    ///   typed `fs/type-mismatch` refusal — the effect never acts THROUGH a
    ///   symlinked parent.
    /// - `target` is stored VERBATIM and never resolved: links may point
    ///   anywhere, inside or outside the root (A5: only traversal is
    ///   contained; the link target is data).
    /// - Unlink-for-replace: an existing file/symlink/special at `rel` is
    ///   removed AS THE THING IT IS — `unlink` takes the name, never the
    ///   target — then the link is created. A
    ///   DIRECTORY at `rel` is a typed refusal, never a recursive removal.
    /// - Races (A3): the lstat→unlink window is safe because unlink never
    ///   follows; the unlink→create window fails EEXIST-shaped if an
    ///   attacker plants a new entry — create never overwrites.
    ///
    /// Parent directories are NOT auto-created: the materializer's plan
    /// orders parent creation before link effects, and silently growing a
    /// chain a plan never named would widen the effect. An absent parent is
    /// a typed NotFound.
    pub fn create_symlink(
        &self,
        rel: &str,
        target: &str,
    ) -> Result<SymlinkOutcome, CheckpointError> {
        self.create_symlink_inner(rel, target, None)
    }

    /// Create a symlink only at an absent name, with no unlink or replace
    /// step. The parent is walked no-follow; an occupied destination,
    /// including one planted concurrently, refuses at the creation syscall.
    /// Parent directories are not auto-created.
    pub fn create_symlink_noreplace(&self, rel: &str, target: &str) -> Result<(), CheckpointError> {
        let components = validate_rel_path(rel)?;
        let (dir, last) = self.walk_parent(&components, rel)?.ok_or_else(|| {
            io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "open link parent",
                rel,
            )
        })?;
        dir.create_symlink(OsStr::new(target), OsStr::new(last))
            .map_err(|error| io_err(error, "create symlink without replacing", rel))
    }

    /// [`Self::create_symlink`] that shows `guard` the entry about to be
    /// replaced (opened, if it is a regular file) right before the unlink, and
    /// replaces it only if the guard accepts.
    pub fn create_symlink_replacing(
        &self,
        rel: &str,
        target: &str,
        guard: ExistingGuard<'_>,
    ) -> Result<SymlinkOutcome, CheckpointError> {
        self.create_symlink_inner(rel, target, Some(guard))
    }

    fn create_symlink_inner(
        &self,
        rel: &str,
        target: &str,
        guard: Option<ExistingGuard<'_>>,
    ) -> Result<SymlinkOutcome, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let (dir, last) = self.walk_parent(&components, rel)?.ok_or_else(|| {
            io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "open link parent",
                rel,
            )
        })?;
        let name = OsStr::new(last);
        match dir.symlink_metadata(name) {
            Ok(meta) => {
                if meta.kind == EntryKind::Dir {
                    return Err(type_mismatch(
                        rel,
                        "file or symlink to replace",
                        "directory",
                    ));
                }
                let replaced = meta.kind;
                match guard {
                    // THE ENTRY IS MOVED ASIDE, looked at, and only then
                    // replaced (`displace.rs`): the link is created at a
                    // vacant name, and a name taken meanwhile is never
                    // overwritten.
                    Some(guard) => match displace(&dir, name, rel, guard)?.vacated() {
                        Some(vacated) => {
                            super::displace::in_the_gap();
                            let placed = dir.create_symlink(OsStr::new(target), name);
                            settle(
                                &dir,
                                name,
                                vacated,
                                placed,
                                guard,
                                &Placement {
                                    rel,
                                    what: "create symlink",
                                    waiting: Waiting::Link(target.to_string()),
                                },
                            )?;
                        }
                        None => {
                            let held = hold_existing(&dir, name, false, rel)?;
                            guard(held.as_existing())?;
                            dir.remove_file(name)
                                .map_err(|e| io_err(e, "unlink for replace", rel))?;
                            dir.create_symlink(OsStr::new(target), name)
                                .map_err(|e| io_err(e, "create symlink", rel))?;
                        }
                    },
                    None => {
                        dir.remove_file(name)
                            .map_err(|e| io_err(e, "unlink for replace", rel))?;
                        dir.create_symlink(OsStr::new(target), name)
                            .map_err(|e| io_err(e, "create symlink", rel))?;
                    }
                }
                Ok(SymlinkOutcome::Replaced { replaced })
            }
            Err(e) if is_absent(&e) => {
                dir.create_symlink(OsStr::new(target), name)
                    .map_err(|e| io_err(e, "create symlink", rel))?;
                Ok(SymlinkOutcome::Created)
            }
            Err(e) => Err(io_err(e, "inspect", rel)),
        }
    }

    /// Set the permission bits of the regular file at `rel`, masked with
    /// [`MODE_MASK`] (the materializer's `Effect::Chmod`).
    ///
    /// No-follow end to end: the parent walk refuses symlinked components,
    /// the terminal lstat refuses a symlink typed, and the backend applies
    /// the mode through a no-follow opened handle (fchmod discipline), so a
    /// file swapped for a symlink inside the check-to-use window fails typed
    /// instead of chmodding the link's target (A3). `Ok(None)` = absent
    /// (C8); a non-regular file is `fs/type-mismatch`.
    pub fn chmod(&self, rel: &str, mode: u32) -> Result<Option<()>, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let (dir, last) = match self.walk_parent(&components, rel)? {
            Some(pair) => pair,
            None => return Ok(None),
        };
        let name = OsStr::new(last);
        match dir.symlink_metadata(name) {
            Ok(meta) => {
                if meta.kind != EntryKind::File {
                    return Err(type_mismatch(rel, "regular file", meta.kind.describe()));
                }
            }
            Err(e) if is_absent(&e) => return Ok(None),
            Err(e) => return Err(io_err(e, "inspect", rel)),
        }
        match dir.chmod(name, mode & MODE_MASK) {
            Ok(()) => Ok(Some(())),
            Err(e) if is_absent(&e) => Ok(None), // vanished since lstat (R3)
            Err(e) if nofollow_refused(&e) => {
                // Swapped to a symlink between lstat and open (A3):
                // contained by no-follow, reported typed.
                Err(type_mismatch(rel, "regular file", "symlink"))
            }
            Err(e) => Err(io_err(e, "chmod", rel)),
        }
    }

    /// Set the permission bits of the DIRECTORY at `rel` (the counterpart of
    /// [`RootedDir::chmod`], which is for regular files only). It exists so a
    /// read-only directory (Go's module cache is the common case) can be made
    /// writable before its entries are removed. The mode is masked to the
    /// permission bits (`0o7777`). Same no-follow discipline end to end: the
    /// parent walk refuses symlinked components, a symlink at the name is
    /// `fs/type-mismatch`, and the mode is applied through a no-follow opened
    /// handle. `Ok(None)` = absent; a non-directory is `fs/type-mismatch`.
    pub fn chmod_dir(&self, rel: &str, mode: u32) -> Result<Option<()>, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let (dir, last) = match self.walk_parent(&components, rel)? {
            Some(pair) => pair,
            None => return Ok(None),
        };
        let name = OsStr::new(last);
        match dir.symlink_metadata(name) {
            Ok(meta) => {
                if meta.kind != EntryKind::Dir {
                    return Err(type_mismatch(rel, "directory", meta.kind.describe()));
                }
            }
            Err(e) if is_absent(&e) => return Ok(None),
            Err(e) => return Err(io_err(e, "inspect", rel)),
        }
        match dir.chmod(name, mode & 0o7777) {
            Ok(()) => Ok(Some(())),
            Err(e) if is_absent(&e) => Ok(None),
            Err(e) if nofollow_refused(&e) => Err(type_mismatch(rel, "directory", "symlink")),
            Err(e) => Err(io_err(e, "chmod", rel)),
        }
    }

    /// Walk all `components` to a directory handle. `Ok(None)` = an
    /// intermediate is absent. Every opened component is checked against the
    /// forbidden-identity set BEFORE the walk descends through it
    /// (enforcement lives here, in the traversal every effect funnels
    /// through; no separate preflight walk exists anywhere).
    pub(super) fn walk(
        &self,
        components: &[String],
        rel: &str,
    ) -> Result<Option<D>, CheckpointError> {
        // One no-follow multi-component open when nothing is forbidden (see
        // `ensure_dir_all`): on Linux the kernel refuses any symlinked
        // component and any escape in the same syscall that walks. An absent
        // chain is the answer; any OTHER failure is re-derived by the
        // component loop below so its typed error is byte-identical.
        if self.forbidden.is_empty() && !self.no_cross_mounts {
            match self.root.open_path(&as_names(components)) {
                Ok(dir) => return Ok(Some(dir)),
                Err(e) if is_absent(&e) => return Ok(None),
                Err(_) => {}
            }
        }
        let mut dir = self.root_handle_clone()?;
        for component in components {
            match self.open_dir_step(&dir, OsStr::new(component)) {
                Ok(child) => {
                    self.check_not_forbidden(&child, rel)?;
                    dir = child;
                }
                Err(e) if is_absent(&e) => return Ok(None),
                Err(e) => return Err(self.step_err(e, rel)),
            }
        }
        Ok(Some(dir))
    }

    /// Whether the entry at `rel` could be deleted or replaced right now,
    /// asked of the OS without changing anything (see
    /// [`ReplaceProbe`](crate::backend::ReplaceProbe)). The parent chain is
    /// walked no-follow like every effect. `Ok(None)`: nothing to report (the
    /// entry or a parent is absent, or this platform has no such question).
    pub fn probe_replace(
        &self,
        rel: &str,
    ) -> Result<Option<crate::backend::ReplaceProbe>, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let Some((dir, last)) = self.walk_parent(&components, rel)? else {
            return Ok(None);
        };
        match dir.probe_replace(OsStr::new(last)) {
            Ok(answer) => Ok(answer),
            Err(e) if is_absent(&e) => Ok(None),
            Err(e) => Err(io_err(e, "probe", rel)),
        }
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
                dir.remove_file(name).map_err(|e| io_err(e, "unlink", rel))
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
                dir.remove_file(name).map_err(|e| io_err(e, "unlink", rel))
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
            Err(e) if is_absent(&e) => return guard(super::Existing::Absent),
            Err(e) => return Err(io_err(e, "inspect", rel)),
        }
        match displace(&dir, name, rel, guard)? {
            Displaced::Nothing | Displaced::Removed => Ok(()),
            Displaced::Aside(aside) => aside.discard(),
            Displaced::Unsupported => remove_in_place_checked(&dir, name, rel, guard),
        }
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

    /// Rename the entry at `from` to `to` (both relative to this authority;
    /// either may be a directory) WITHOUT replacing anything at `to`: an
    /// occupied destination is a typed failure. Both parent chains are walked
    /// no-follow through the authority, and the rename itself is one
    /// `renameat`-style call between the two pinned parent handles, so an
    /// ancestor swapped for a link refuses instead of moving something
    /// elsewhere. The entry is moved as the thing it is: a symlink is moved
    /// as a link, never followed. Absence of `from` is the `ENOENT`-coded
    /// error, not success: a caller that renames expects the thing to be
    /// there.
    pub fn rename_noreplace(&self, from: &str, to: &str) -> Result<(), CheckpointError> {
        let from_components = validate_rel_path(from)?;
        let to_components = validate_rel_path(to)?;
        let (from_dir, from_name) = self.walk_parent(&from_components, from)?.ok_or_else(|| {
            io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "rename source",
                from,
            )
        })?;
        let (to_dir, to_name) = self.walk_parent(&to_components, to)?.ok_or_else(|| {
            io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "rename target parent",
                to,
            )
        })?;
        from_dir
            .rename_noreplace(OsStr::new(from_name), &to_dir, OsStr::new(to_name))
            .map_err(|e| io_err(e, "rename", from))
    }

    /// Rename the entry `from` of THIS directory (one component) to `to` in
    /// `dest` (one component), without replacing anything, as one
    /// `renameat`-style call between the two directories these authorities
    /// hold open. Unlike [`Self::rename_noreplace`] no path is resolved at
    /// all: a directory on the way renamed aside and replaced after these
    /// handles were opened changes nothing, the held ones are what is moved
    /// through (`ws restore` places its staged tree this way).
    pub fn rename_noreplace_into(
        &self,
        from: &str,
        dest: &RootedDir<D>,
        to: &str,
    ) -> Result<(), CheckpointError> {
        for name in [from, to] {
            if validate_rel_path(name)?.len() != 1 {
                return Err(io_err(
                    io::Error::from(io::ErrorKind::InvalidInput),
                    "rename_noreplace_into takes single names",
                    name,
                ));
            }
        }
        self.root
            .rename_noreplace(OsStr::new(from), &dest.root, OsStr::new(to))
            .map_err(|e| io_err(e, "rename", from))
    }

    /// [`Self::walk_parent`] one component at a time with the kernel refusing
    /// to cross any mount (`RESOLVE_NO_XDEV`); the same forbidden-identity
    /// and no-follow rules apply.
    pub(super) fn walk_parent_no_xdev<'a>(
        &self,
        components: &'a [String],
        rel: &str,
    ) -> Result<Option<(D, &'a str)>, CheckpointError> {
        let (parent, last) = components.split_at(components.len() - 1);
        let mut dir = self.root_handle_clone()?;
        for component in parent {
            match dir.open_subdir_no_xdev(OsStr::new(component)) {
                Ok(child) => {
                    self.check_not_forbidden(&child, rel)?;
                    dir = child;
                }
                Err(e) if is_absent(&e) => return Ok(None),
                Err(e) => return Err(no_xdev_err(e, rel)),
            }
        }
        Ok(Some((dir, last[0].as_str())))
    }

    /// Walk to the parent of the last component, returning it and the final
    /// component name.
    pub(super) fn walk_parent<'a>(
        &self,
        components: &'a [String],
        rel: &str,
    ) -> Result<Option<(D, &'a str)>, CheckpointError> {
        let (parent, last) = components.split_at(components.len() - 1);
        match self.walk(parent, rel)? {
            Some(dir) => Ok(Some((dir, last[0].as_str()))),
            None => Ok(None),
        }
    }

    pub(super) fn root_handle_clone(&self) -> Result<D, CheckpointError> {
        self.root
            .try_clone()
            .map_err(|e| io_err(e, "clone root handle", "<root>"))
    }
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
) -> Result<(), CheckpointError> {
    let held = hold_existing(dir, name, true, rel)?;
    if matches!(held, Held::Directory) {
        return Err(type_mismatch(rel, "file or symlink to unlink", "directory"));
    }
    guard(held.as_existing())?;
    match held {
        Held::Absent | Held::Directory => Ok(()),
        Held::Link(_, Some(handle)) | Held::Other(Some(handle)) => dir
            .remove_opened_file(name, &handle)
            .map_err(|e| io_err(e, "unlink", rel)),
        Held::Link(_, None) | Held::Other(None) => {
            dir.remove_file(name).map_err(|e| io_err(e, "unlink", rel))
        }
        Held::File(file) => {
            #[cfg(not(windows))]
            {
                let same = match dir.open_file(name) {
                    Ok(now) => {
                        crate::backend::publication_identity(&now).ok()
                            == crate::backend::publication_identity(&file).ok()
                    }
                    Err(e) if is_absent(&e) => return Ok(()),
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
            dir.remove_opened_file(name, &file)
                .map_err(|e| io_err(e, "unlink", rel))
        }
    }
}

/// Borrow validated path components as `&str` names for
/// [`DirHandle::open_path`].
fn as_names(components: &[String]) -> Vec<&str> {
    components.iter().map(String::as_str).collect()
}
