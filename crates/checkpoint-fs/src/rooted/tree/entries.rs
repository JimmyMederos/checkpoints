use std::ffi::OsStr;
use std::io::{self};

use checkpoint_format::CheckpointError;

use crate::backend::{DirHandle, EntryKind};
use crate::error::{io as io_err, type_mismatch};
use crate::path::validate_rel_path;

use super::super::displace::{displace, settle, Placement, Waiting};
use super::super::{
    hold_existing, is_absent, nofollow_refused, ExistingGuard, RootedDir, SymlinkOutcome, MODE_MASK,
};
use super::removal::unlink_err;

impl<D: DirHandle> RootedDir<D> {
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
                            super::super::displace::in_the_gap();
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
                            dir.remove_file(name).map_err(|e| unlink_err(e, rel))?;
                            dir.create_symlink(OsStr::new(target), name)
                                .map_err(|e| io_err(e, "create symlink", rel))?;
                        }
                    },
                    None => {
                        dir.remove_file(name).map_err(|e| unlink_err(e, rel))?;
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
        self.chmod_file(rel, mode, false)
    }

    /// Apply the mode and fsync the same no-follow regular file handle.
    #[cfg(target_os = "macos")]
    pub fn chmod_durable(&self, rel: &str, mode: u32) -> Result<Option<()>, CheckpointError> {
        self.chmod_file(rel, mode, true)
    }

    fn chmod_file(&self, rel: &str, mode: u32, _sync: bool) -> Result<Option<()>, CheckpointError> {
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
        #[cfg(target_os = "macos")]
        if _sync {
            use std::os::unix::fs::PermissionsExt;

            let file = match dir.open_file(name) {
                Ok(file) => file,
                Err(e) if is_absent(&e) => return Ok(None),
                Err(e) if nofollow_refused(&e) => {
                    return Err(type_mismatch(rel, "regular file", "symlink"));
                }
                Err(e) => return Err(io_err(e, "open file for chmod", rel)),
            };
            let metadata = file
                .metadata()
                .map_err(|e| io_err(e, "inspect opened file", rel))?;
            if !metadata.is_file() {
                return Err(type_mismatch(rel, "regular file", "non-regular entry"));
            }
            file.set_permissions(std::fs::Permissions::from_mode(mode & MODE_MASK))
                .map_err(|e| io_err(e, "chmod", rel))?;
            crate::sync_regular_file(&file).map_err(|e| io_err(e, "fsync file", rel))?;
            return Ok(Some(()));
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

    /// Whether the entry at `rel` could be deleted or replaced right now,
    /// asked of the OS without changing anything (see
    /// [`ReplaceProbe`](crate::backend::ReplaceProbe)). The parent chain is
    /// walked no-follow like every effect. `Ok(None)`: nothing to report (the
    /// entry or a parent is absent, or this platform has no such question).
    pub fn probe_replace(
        &self,
        rel: &str,
    ) -> Result<Option<crate::backend::ReplaceProbe>, CheckpointError> {
        self.probed(rel, |dir, name| dir.probe_replace(name))
    }

    /// [`Self::probe_replace`] for the first look at many files: at once, and
    /// `HeldOpen` is not final (see
    /// [`DirHandle::ask_replace`](crate::backend::DirHandle::ask_replace)).
    pub fn ask_replace(
        &self,
        rel: &str,
    ) -> Result<Option<crate::backend::ReplaceProbe>, CheckpointError> {
        self.probed(rel, |dir, name| dir.ask_replace(name))
    }

    fn probed(
        &self,
        rel: &str,
        probe: impl Fn(&D, &OsStr) -> io::Result<Option<crate::backend::ReplaceProbe>>,
    ) -> Result<Option<crate::backend::ReplaceProbe>, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let Some((dir, last)) = self.walk_parent(&components, rel)? else {
            return Ok(None);
        };
        match probe(&dir, OsStr::new(last)) {
            Ok(answer) => Ok(answer),
            Err(e) if is_absent(&e) => Ok(None),
            Err(e) => Err(io_err(e, "probe", rel)),
        }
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

    /// Rename the directory `from` of THIS directory (one component) to `to`
    /// in `dest` (one component), where nothing or an EMPTY directory is, in
    /// one step: `rename(2)` of a directory puts it in the place of an empty
    /// one, and of nothing else. One that holds anything (`ENOTEMPTY`), a file
    /// or a link (`ENOTDIR`) and a mount point (`EBUSY`) stay as they are.
    /// `from` must be a directory: of a file, the same call replaces files.
    #[cfg(unix)]
    pub fn rename_dir_over_empty_into(
        &self,
        from: &str,
        dest: &RootedDir<D>,
        to: &str,
    ) -> Result<(), CheckpointError> {
        for name in [from, to] {
            if validate_rel_path(name)?.len() != 1 {
                return Err(io_err(
                    io::Error::from(io::ErrorKind::InvalidInput),
                    "rename_dir_over_empty_into takes single names",
                    name,
                ));
            }
        }
        let meta = self
            .root
            .symlink_metadata(OsStr::new(from))
            .map_err(|e| io_err(e, "inspect", from))?;
        if meta.kind != crate::EntryKind::Dir {
            return Err(io_err(
                io::Error::from(io::ErrorKind::NotADirectory),
                "rename over an empty directory",
                from,
            ));
        }
        self.root
            .rename(OsStr::new(from), &dest.root, OsStr::new(to))
            .map_err(|e| io_err(e, "rename", from))
    }
}
