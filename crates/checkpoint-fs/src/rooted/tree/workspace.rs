//! WORKSPACE REMOVAL through a rooted authority: what a reclaim's delete, a
//! recycle's clear and a staging cleanup do to the direct children of a held
//! directory (Windows parity DESIGN B6). Never for `restore-files`, `load` or
//! `take`.
//!
//! Every operation here acts on ONE direct child of the held directory,
//! handle-relative and no-follow, as the rest of the authority does, and:
//!
//! - unlinks through the backend's `*_for_workspace` calls: a read-only entry
//!   goes too, a regular file is held with writers kept out while it is
//!   deleted, and a reparse point that is not a link is refused (B6a, B6b,
//!   review round 2's B4(a));
//! - opens a child directory only when it may be emptied: not across a mount
//!   or a bind link, and (Windows) not when it compares names exactly or is
//!   a reparse point that is not a link (B6b, B6d);
//! - takes a name either CHECKED as a portable path component (C5: what a
//!   rescue holds can only have such names) or LISTED, exactly as the held
//!   directory's own listing gave it, for the regions nothing is rescued from
//!   (B6f: `CON` or `trail.` under an ignored `node_modules` is deletable
//!   there, as the kernel names it, never re-read as a path).

use std::ffi::OsStr;
use std::path::Path;

use checkpoint_format::CheckpointError;

use crate::backend::{DirHandle, EntryKind, EntryMeta, Unlinked};
use crate::error::{io as io_err, path_invalid, type_mismatch};
use crate::path::validate_rel_path;

use super::super::displace::Unlink;
use super::super::{is_absent, no_xdev_err, nofollow_refused, ExistingGuard, RootedDir};
use super::removal::{removed_after_displace, unlink_err};

/// A direct child's name, as a workspace removal holds it.
#[derive(Debug, Clone, Copy)]
pub enum ChildName<'a> {
    /// A name a checkpoint path can spell: checked as one (C5 refuses
    /// `CON`, a trailing dot or space, a colon, a separator), as every other
    /// operation of the authority checks it.
    Checked(&'a str),
    /// A name the held directory's own listing gave, used as it is: one
    /// native component (no separator, no NUL, not `.` or `..`, and on
    /// Windows no colon, which would name a stream). For the regions a
    /// removal rescues nothing from.
    Listed(&'a OsStr),
}

impl<'a> ChildName<'a> {
    /// The name to hand the backend, once it is known to be one component.
    pub(crate) fn name(self) -> Result<&'a OsStr, CheckpointError> {
        match self {
            ChildName::Checked(name) => {
                if validate_rel_path(name)?.len() != 1 {
                    return Err(path_invalid(name, "expected one component"));
                }
                Ok(OsStr::new(name))
            }
            ChildName::Listed(name) => {
                let bytes = name.as_encoded_bytes();
                let one = Path::new(name).file_name() == Some(name)
                    && !bytes.contains(&0)
                    && !(cfg!(windows) && bytes.contains(&b':'));
                if !one {
                    return Err(path_invalid(
                        &name.to_string_lossy(),
                        "expected one native name",
                    ));
                }
                Ok(name)
            }
        }
    }

    /// The name for messages.
    fn shown(self) -> String {
        match self {
            ChildName::Checked(name) => name.to_string(),
            ChildName::Listed(name) => name.to_string_lossy().into_owned(),
        }
    }
}

impl<D: DirHandle> RootedDir<D> {
    /// May a workspace removal empty THIS directory, the top of what it
    /// deletes? Windows refuses a volume other than a local fixed NTFS one, a
    /// folder in a cloud sync root (D9: a delete there reaches the cloud), a
    /// case-sensitive folder (D7) and one that is a reparse point other than
    /// a link. Elsewhere there is nothing to refuse.
    pub fn check_workspace_root(&self) -> Result<(), CheckpointError> {
        self.root.begin_workspace_removal();
        self.root
            .check_workspace_root()
            .map_err(|e| io_err(e, "check the tree for a workspace removal", "<root>"))
    }

    /// The part of [`Self::check_workspace_root`] that holds for any
    /// directory a removal empties, the top of disposable contents too (a
    /// staging container, a worktree's administrative directory): not
    /// case-sensitive, not a reparse point other than a link. The volume and
    /// the sync root are not asked about.
    pub fn check_workspace_dir(&self) -> Result<(), CheckpointError> {
        self.root.begin_workspace_removal();
        self.root
            .check_workspace_dir()
            .map_err(|e| io_err(e, "check the directory for a workspace removal", "<root>"))
    }

    /// lstat the direct child `name`. `Ok(None)` = absent.
    pub fn workspace_child_metadata(
        &self,
        name: ChildName<'_>,
    ) -> Result<Option<EntryMeta>, CheckpointError> {
        let os = name.name()?;
        self.root.begin_workspace_removal();
        let shown = name.shown();
        #[cfg(feature = "test-dt-unknown")]
        if let Err(e) = crate::dt_unknown_test::before_metadata(&shown) {
            if is_absent(&e) {
                return Ok(None);
            }
            return Err(io_err(e, "metadata", &shown));
        }
        match self.root.symlink_metadata(os) {
            Ok(meta) => Ok(Some(meta)),
            Err(e) if is_absent(&e) => Ok(None),
            Err(e) => Err(io_err(e, "metadata", &shown)),
        }
    }

    /// Open the direct child directory `name` to empty it: no-follow, never
    /// across a mount or a bind link (`fs/mount-boundary`), never into a
    /// forbidden identity, and only when the backend says a workspace
    /// removal may empty it ([`DirHandle::check_workspace_dir`]).
    pub fn open_workspace_child(
        &self,
        name: ChildName<'_>,
    ) -> Result<RootedDir<D>, CheckpointError> {
        let os = name.name()?;
        self.root.begin_workspace_removal();
        let shown = name.shown();
        let root = self
            .root
            .open_subdir_no_xdev(os)
            .map_err(|e| no_xdev_err(e, &shown))?;
        let identity = root
            .identity()
            .map_err(|e| io_err(e, "witness child root identity", &shown))?;
        self.check_identity_not_forbidden(identity, &shown)?;
        root.check_workspace_dir()
            .map_err(|e| io_err(e, "open for a workspace removal", &shown))?;
        Ok(RootedDir {
            root,
            identity,
            forbidden: self.forbidden.clone(),
            no_cross_mounts: self.no_cross_mounts,
            acquired_from: None,
        })
    }

    /// Set the permission bits of the direct child DIRECTORY `name` (a
    /// read-only directory must be made writable before its entries can go),
    /// as [`Self::chmod_dir`] does. `Ok(None)` = absent.
    pub fn chmod_workspace_child_dir(
        &self,
        name: ChildName<'_>,
        mode: u32,
    ) -> Result<Option<()>, CheckpointError> {
        let os = name.name()?;
        let shown = name.shown();
        match self.root.symlink_metadata(os) {
            Ok(meta) if meta.kind != EntryKind::Dir => {
                return Err(type_mismatch(&shown, "directory", meta.kind.describe()))
            }
            Ok(_) => {}
            Err(e) if is_absent(&e) => return Ok(None),
            Err(e) => return Err(io_err(e, "inspect", &shown)),
        }
        match self.root.chmod(os, mode & 0o7777) {
            Ok(()) => Ok(Some(())),
            Err(e) if is_absent(&e) => Ok(None),
            Err(e) if nofollow_refused(&e) => Err(type_mismatch(&shown, "directory", "symlink")),
            Err(e) => Err(io_err(e, "chmod", &shown)),
        }
    }

    /// Unlink the direct child `name` (a file or a link, never a directory)
    /// with no look at its content: for what a removal rescues nothing from
    /// (ignored roots, approved metadata, disposable contents). Absent is
    /// done.
    pub fn remove_workspace_child(&self, name: ChildName<'_>) -> Result<Unlinked, CheckpointError> {
        let os = name.name()?;
        self.root.begin_workspace_removal();
        let shown = name.shown();
        match self.root.symlink_metadata(os) {
            Ok(meta) if meta.kind == EntryKind::Dir => Err(type_mismatch(
                &shown,
                "file or symlink to unlink",
                "directory",
            )),
            Ok(_) => match self.root.remove_file_for_workspace(os) {
                Ok(unlinked) => Ok(unlinked),
                Err(e) if is_absent(&e) => Ok(Unlinked::default()),
                Err(e) => Err(unlink_err(e, &shown)),
            },
            Err(e) if is_absent(&e) => Ok(Unlinked::default()),
            Err(e) => Err(io_err(e, "inspect", &shown)),
        }
    }

    /// [`Self::remove_entry_no_xdev_guarded`] for the direct child `name`,
    /// as a workspace removal unlinks: the entry is moved aside (or, on
    /// Windows, held with writers kept out), shown to `guard`, and unlinked
    /// only if the guard accepts. For project data, whose names are always
    /// checked (the rescue can only hold such names).
    pub fn remove_workspace_child_guarded(
        &self,
        name: &str,
        guard: ExistingGuard<'_>,
    ) -> Result<Unlinked, CheckpointError> {
        let os = ChildName::Checked(name).name()?;
        self.root.begin_workspace_removal();
        match self.root.symlink_metadata(os) {
            Ok(meta) if meta.kind == EntryKind::Dir => {
                return Err(type_mismatch(
                    name,
                    "file or symlink to unlink",
                    "directory",
                ))
            }
            Ok(_) => {}
            Err(e) if is_absent(&e) => {
                guard(crate::Existing::Absent)?;
                return Ok(Unlinked::default());
            }
            Err(e) => return Err(io_err(e, "inspect", name)),
        }
        removed_after_displace(&self.root, os, name, guard, Unlink::Workspace)
    }

    /// Remove the EMPTY direct child directory `name` (a read-only one too).
    /// A directory that still holds anything is the kernel's refusal, never
    /// a recursive removal.
    pub fn remove_empty_workspace_child_dir(
        &self,
        name: ChildName<'_>,
    ) -> Result<Unlinked, CheckpointError> {
        let os = name.name()?;
        self.root.begin_workspace_removal();
        let shown = name.shown();
        self.root
            .remove_dir_for_workspace(os)
            .map_err(|e| io_err(e, "rmdir", &shown))
    }
}
