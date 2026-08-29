use std::ffi::OsStr;
use std::io::{self};

use checkpoint_format::CheckpointError;

use crate::backend::{DirHandle, EntryKind};
use crate::error::{io as io_err, type_mismatch};
use crate::path::validate_rel_path;

use super::{
    is_absent, nofollow_refused, open_subdir_err, RemovalWitness, RootedDir, SymlinkOutcome,
    MODE_MASK,
};

impl<D: DirHandle> RootedDir<D> {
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

    /// Remove exactly the regular file represented by `witness`, then sync
    /// its parent directory where supported. `Ok(false)` means already absent.
    pub fn remove_witnessed_file_durable(
        &self,
        rel: &str,
        witness: &RemovalWitness,
    ) -> Result<bool, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let Some((dir, last)) = self.walk_parent(&components, rel)? else {
            return Ok(false);
        };
        let mut random = [0_u8; 16];
        getrandom::getrandom(&mut random).map_err(|error| {
            checkpoint_format::error::refusal(
                "random/entropy-unavailable",
                format!("OS entropy source unavailable ({error}); refusing to derive a predictable removal tombstone"),
                checkpoint_format::JsonObject::from([(
                    "source",
                    checkpoint_format::JsonValue::from("getrandom"),
                )]),
            )
        })?;
        let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let tombstone = format!(".checkpoint-gc-remove-{suffix}");
        match dir.rename(OsStr::new(last), &dir, OsStr::new(&tombstone)) {
            Ok(()) => {}
            Err(e) if is_absent(&e) => return Ok(false),
            Err(e) => return Err(io_err(e, "isolate witnessed removal", rel)),
        }
        let current = match dir.open_file(OsStr::new(&tombstone)) {
            Ok(file) => file,
            Err(e) => return Err(io_err(e, "open isolated removal", rel)),
        };
        let current_identity = crate::backend::publication_identity(&current)
            .map_err(|e| io_err(e, "re-witness file identity", rel))?;
        if current_identity != witness.identity {
            let _ = dir.rename(OsStr::new(&tombstone), &dir, OsStr::new(last));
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
        dir.remove_file(OsStr::new(&tombstone))
            .map_err(|e| io_err(e, "unlink witnessed file", rel))?;
        dir.sync_dir()
            .map_err(|e| io_err(e, "sync removal parent", rel))?;
        drop(current);
        Ok(true)
    }

    /// Create the directory chain for `rel` (every component a real
    /// directory, type-checked on open). Mirrors `ensureDir` in durable.mjs.
    /// Each opened or freshly created component is forbidden-identity
    /// checked before the walk descends through it (BLOCKER 1).
    pub fn ensure_dir_all(&self, rel: &str) -> Result<(), CheckpointError> {
        let components = validate_rel_path(rel)?;
        let mut dir = self.root_handle_clone()?;
        for component in &components {
            let name = OsStr::new(component);
            match dir.open_subdir(name) {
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
                    let child = dir.open_subdir(name).map_err(|e| open_subdir_err(e, rel))?;
                    // A component swapped in under the creation race lands
                    // here too: the re-opened child is identity-checked
                    // before anything descends through it.
                    self.check_not_forbidden(&child, rel)?;
                    dir = child;
                }
                Err(e) => return Err(open_subdir_err(e, rel)),
            }
        }
        Ok(())
    }

    /// Create the symlink `rel` → `target` (R-3), under the materializer's
    /// effect discipline: this is the link effect of a reconciliation plan
    /// (`Effect::CreateLink`/`Effect::RewriteLink` in checkpoint-reconcile),
    /// mirroring the JS restore's `rm(force) + symlink(target, resolved)`
    /// (files-restore.mjs:1103-1104) without ever following anything.
    ///
    /// - The parent chain is walked component-by-component through opened
    ///   no-follow handles (C2/C3); a symlink in ANY parent component is a
    ///   typed `fs/type-mismatch` refusal — the effect never acts THROUGH a
    ///   symlinked parent.
    /// - `target` is stored VERBATIM and never resolved: links may point
    ///   anywhere, inside or outside the root (A5: only traversal is
    ///   contained; the link target is data, exactly like JS
    ///   `symlink(entry.target, resolved)`).
    /// - Unlink-for-replace: an existing file/symlink/special at `rel` is
    ///   removed AS THE THING IT IS — `unlink` takes the name, never the
    ///   target (files-restore.mjs:1041-1043) — then the link is created. A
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
                dir.remove_file(name)
                    .map_err(|e| io_err(e, "unlink for replace", rel))?;
                dir.create_symlink(OsStr::new(target), name)
                    .map_err(|e| io_err(e, "create symlink", rel))?;
                Ok(SymlinkOutcome::Replaced {
                    replaced: meta.kind,
                })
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
    /// [`MODE_MASK`] (R-3; the materializer's `Effect::Chmod`, mirroring
    /// files-restore.mjs:1130,1146 `chmod(resolved, entry.mode & MODE_MASK)`).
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

    /// Walk all `components` to a directory handle. `Ok(None)` = an
    /// intermediate is absent. Every opened component is checked against the
    /// forbidden-identity set BEFORE the walk descends through it (BLOCKER 1
    /// — enforcement lives here, in the traversal every effect funnels
    /// through; no separate preflight walk exists anywhere).
    pub(super) fn walk(
        &self,
        components: &[String],
        rel: &str,
    ) -> Result<Option<D>, CheckpointError> {
        let mut dir = self.root_handle_clone()?;
        for component in components {
            match dir.open_subdir(OsStr::new(component)) {
                Ok(child) => {
                    self.check_not_forbidden(&child, rel)?;
                    dir = child;
                }
                Err(e) if is_absent(&e) => return Ok(None),
                Err(e) => return Err(open_subdir_err(e, rel)),
            }
        }
        Ok(Some(dir))
    }

    /// THE UNLINK EFFECT (the materializer's `Effect::Unlink`, mirroring
    /// files-restore.mjs:1041-1043): remove the entry at `rel` AS THE THING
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

    /// THE RMDIR EFFECT (files-restore.mjs husk pass): remove an EMPTY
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
            .open_subdir(OsStr::new("."))
            .map_err(|e| io_err(e, "clone root handle", "<root>"))
    }
}
