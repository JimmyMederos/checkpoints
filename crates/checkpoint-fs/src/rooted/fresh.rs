//! [`FreshTree`]: building a whole new tree inside a directory this process
//! has just created, fast.
//!
//! The general effect primitives ([`RootedDir::durable_write`],
//! [`RootedDir::create_symlink`], [`RootedDir::ensure_dir_all`]) assume they
//! act on a tree somebody else may have shaped: each one walks from the root
//! to the parent again, stages under a random name, renames over, and looks
//! at what it replaces. Writing a checkpoint out into a NEW directory needs
//! none of that, because nothing is there to replace:
//!
//! - **The root is created exclusively** ([`RootedDir::create_fresh_tree`]:
//!   `mkdirat`, which fails on any existing name, then a no-follow open of
//!   it). There is no constructor over a directory this process did not just
//!   make.
//! - **Every directory is created once and its handle kept** ([`Self::create_dir`]),
//!   keyed by its root-relative path. A file is created in its parent's
//!   held handle: no walk from the root, ever (C2/R1 hold trivially: every
//!   operation is relative to a handle this tree opened, one component).
//!   A directory is created with `mkdirat` (which never follows and fails on
//!   any existing name) and opened no-follow and `O_DIRECTORY`; anything
//!   that took the name in between is refused, and the forbidden identities
//!   and mount refusal of the authority it was made from apply to it.
//! - **A file is created at its final name** with
//!   `O_CREAT|O_EXCL|O_WRONLY|O_NOFOLLOW|O_CLOEXEC` and its mode
//!   ([`DirHandle::create_file_with_mode`]): it can never open, truncate or
//!   write through an existing entry or a link. No staging name, no rename:
//!   the whole tree is what is staged, and the caller places it with one
//!   no-replace rename ([`RootedDir::rename_noreplace_into`]). The umask
//!   applies to a mode given at create; when the process umask would strip a
//!   bit of the mode (or the mode carries setuid/setgid/sticky bits, or the
//!   umask cannot be read), the mode is set again on the open handle
//!   (`fchmod`), never by name.
//! - **A link is created with `symlinkat`**: it fails on an existing name and
//!   stores the target verbatim, never resolved (A5).
//! - **Durability is one barrier** chosen by the caller: [`Self::sync_filesystem`]
//!   (`syncfs` on the tree's held root descriptor, which was opened before
//!   anything was written into it) where the platform has it, or a per-file
//!   sync at write time plus [`Self::sync_directories`] where it does not.
//! - **A failed build is removed by what it made** ([`Self::discard`]): the
//!   entries the caller wrote are unlinked through their parents' held
//!   handles and the directories removed deepest first with `rmdir`, which
//!   cannot remove anything this tree did not account for. Anything else
//!   found there leaves the directory standing and the error says so.
//!
//! The tree is safe to write from several threads at once once its
//! directories exist: [`Self::write_file`] and [`Self::create_symlink`] take
//! `&self` and touch only the held handles.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{self, Write};

use checkpoint_format::CheckpointError;

use crate::backend::{DirHandle, NameSemantics};
use crate::error::io as io_err;
use crate::path::validate_rel_path;

use super::{is_absent, RootedDir, MODE_MASK};

/// A tree under construction in a directory this process created
/// exclusively. See the module docs.
pub struct FreshTree<D: DirHandle> {
    /// The tree's root: a child authority of the directory it was made in,
    /// carrying that authority's forbidden identities and mount refusal.
    root: RootedDir<D>,
    /// Held directory handles by root-relative path (`""` is not stored:
    /// the root's own handle is `root.root`).
    dirs: HashMap<String, D>,
    /// The process umask, when it can be read (Linux: `/proc/self/status`).
    umask: Option<u32>,
}

impl<D: DirHandle> RootedDir<D> {
    /// Create the directory `name` (one component) EXCLUSIVELY in this
    /// directory and return a [`FreshTree`] over it. An existing entry of
    /// any kind at `name` refuses at the creation syscall; the new tree
    /// inherits this authority's forbidden identities and mount refusal.
    pub fn create_fresh_tree(&self, name: &str) -> Result<FreshTree<D>, CheckpointError> {
        let root = self.create_child_root_exclusive(name)?;
        Ok(FreshTree {
            root,
            dirs: HashMap::new(),
            umask: process_umask(),
        })
    }

    /// Create a private, uniquely named directory `<prefix><pid>-<random>`
    /// in this directory (exclusively, then mode 0700) and return its name
    /// and authority: the staging container a whole tree is built in before
    /// one rename places it. The name is OS randomness (no deterministic
    /// fallback); exclusivity rests on the creating syscall.
    pub fn create_private_dir(
        &self,
        prefix: &str,
    ) -> Result<(String, RootedDir<D>), CheckpointError> {
        let name = super::publication::staging_name(prefix.trim_end_matches('-'))?;
        // `staging_name` ends in `.tmp`, which is a file's suffix: drop it.
        let name = name.trim_end_matches(".tmp").to_string();
        let child = self.create_child_root_exclusive(&name)?;
        // Through the held handle (`.` of the new directory), never by name.
        #[cfg(unix)]
        if let Err(err) = child.root.chmod(OsStr::new("."), 0o700) {
            drop(child);
            let _ = self.remove_empty_dir(&name);
            return Err(io_err(err, "make staging private", &name));
        }
        Ok((name, child))
    }
}

impl<D: DirHandle> RootedDir<D> {
    /// fsync THIS directory through the held handle, with no path resolved
    /// and no binding check: for a rename into it that has already happened
    /// and must be made durable whatever its name now is.
    pub fn sync_held_directory(&self) -> Result<bool, CheckpointError> {
        self.root
            .sync_dir()
            .map_err(|e| io_err(e, "sync dir", "<root>"))
    }
}

impl<D: DirHandle> FreshTree<D> {
    /// The tree's root authority (for reading the tree back, naming its
    /// filesystem, syncing it).
    pub fn root(&self) -> &RootedDir<D> {
        &self.root
    }

    /// How the filesystem the tree is on compares and accepts names, asked
    /// of the tree's own root handle (a `chattr +F` parent is inherited).
    pub fn name_semantics(&self) -> NameSemantics {
        self.root.name_semantics()
    }

    /// How many directories this tree has created below its root.
    pub fn directory_count(&self) -> usize {
        self.dirs.len()
    }

    /// The held handle of the directory at `rel` (`""` = the root).
    fn dir(&self, rel: &str) -> Option<&D> {
        if rel.is_empty() {
            Some(&self.root.root)
        } else {
            self.dirs.get(rel)
        }
    }

    /// Split a validated root-relative path into its held parent directory
    /// and its last component.
    fn parent_of<'a>(&self, rel: &'a str) -> Result<(&D, &'a str), CheckpointError> {
        validate_rel_path(rel)?;
        let (parent, name) = match rel.rsplit_once('/') {
            Some((parent, name)) => (parent, name),
            None => ("", rel),
        };
        let dir = self.dir(parent).ok_or_else(|| {
            io_err(
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "the parent directory was not created in this tree",
                ),
                "find parent in fresh tree",
                rel,
            )
        })?;
        Ok((dir, name))
    }

    /// Create the directory `rel` (its parent must already have been created
    /// in this tree, or be the root) and keep its handle. Creating every
    /// directory of a sorted path list in order satisfies that: a parent
    /// sorts before its children. Creating a directory that exists — one
    /// this tree made, or anything that took the name — is an error: a fresh
    /// tree has nothing to merge with.
    pub fn create_dir(&mut self, rel: &str) -> Result<(), CheckpointError> {
        if self.dirs.contains_key(rel) {
            return Ok(());
        }
        let (parent, name) = self.parent_of(rel)?;
        let os = OsStr::new(name);
        parent
            .create_dir(os)
            .map_err(|e| io_err(e, "create directory", rel))?;
        let child = self
            .root
            .open_dir_step(parent, os)
            .map_err(|e| self.root.step_err(e, rel))?;
        self.root.check_not_forbidden(&child, rel)?;
        self.dirs.insert(rel.to_string(), child);
        Ok(())
    }

    /// Create the regular file `rel` (its parent created in this tree) with
    /// `bytes`, exclusively and at its final name, with `mode` (masked to
    /// [`MODE_MASK`]) when given. `sync` flushes the file before it is
    /// closed, for a platform where the tree cannot be made durable in one
    /// barrier. A partly written file stays where it is: [`Self::discard`]
    /// removes it.
    pub fn write_file(
        &self,
        rel: &str,
        bytes: &[u8],
        mode: Option<u32>,
        sync: bool,
    ) -> Result<(), CheckpointError> {
        let (dir, name) = self.parent_of(rel)?;
        let os = OsStr::new(name);
        let mut file = match mode {
            Some(mode) => dir.create_file_with_mode(os, mode & MODE_MASK),
            None => dir.create_staging(os),
        }
        .map_err(|e| io_err(e, "create file", rel))?;
        if let Some(mode) = mode {
            self.fix_mode(&file, mode & MODE_MASK, rel)?;
        }
        file.write_all(bytes)
            .map_err(|e| io_err(e, "write file", rel))?;
        if sync {
            file.sync_all().map_err(|e| io_err(e, "sync file", rel))?;
        }
        Ok(())
    }

    /// Set `mode` again on the open handle when the create call may not have
    /// produced it exactly (see the module docs).
    fn fix_mode(&self, file: &std::fs::File, mode: u32, rel: &str) -> Result<(), CheckpointError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let exact =
                matches!(self.umask, Some(umask) if mode & umask == 0 && mode & 0o7000 == 0);
            if !exact {
                file.set_permissions(std::fs::Permissions::from_mode(mode))
                    .map_err(|e| io_err(e, "chmod file", rel))?;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (file, mode, rel, self.umask);
        }
        Ok(())
    }

    /// Create the symlink `rel` → `target` (its parent created in this tree).
    /// The target is stored verbatim and never resolved (A5); an existing
    /// entry at `rel` is an error, never replaced.
    pub fn create_symlink(&self, rel: &str, target: &str) -> Result<(), CheckpointError> {
        let (dir, name) = self.parent_of(rel)?;
        dir.create_symlink(OsStr::new(target), OsStr::new(name))
            .map_err(|e| {
                if e.kind() == io::ErrorKind::Unsupported {
                    crate::error::link_unsupported(rel)
                } else {
                    io_err(e, "create symlink", rel)
                }
            })
    }

    /// fsync every directory this tree created, and its root (for platforms
    /// without [`Self::sync_filesystem`]; a no-op answer `false` where
    /// directories cannot be synced).
    pub fn sync_directories(&self) -> Result<bool, CheckpointError> {
        let mut synced = true;
        for (rel, dir) in &self.dirs {
            synced &= dir.sync_dir().map_err(|e| io_err(e, "sync dir", rel))?;
        }
        synced &= self
            .root
            .root
            .sync_dir()
            .map_err(|e| io_err(e, "sync dir", ""))?;
        Ok(synced)
    }

    /// Make everything written to the filesystem the tree is on durable in
    /// one barrier (`syncfs` on the tree's held root descriptor, opened when
    /// the tree was created, so a writeback error any write into it met is
    /// reported). `false` where the platform has no such call.
    pub fn sync_filesystem(&self) -> Result<bool, CheckpointError> {
        self.root.sync_filesystem()
    }

    /// Remove what this build made: each of `entries` (the files and links
    /// the caller wrote or tried to write; absent ones are skipped) through
    /// its parent's held handle, then every directory this tree created,
    /// deepest first, with `rmdir`. The tree's root itself is left for the
    /// caller to remove from its parent (it is a name there). Stops at the
    /// first entry or directory that cannot be removed, which `rmdir` makes
    /// the case for anything this tree did not make.
    pub fn discard<'a>(
        self,
        entries: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), CheckpointError> {
        for rel in entries {
            let Ok((dir, name)) = self.parent_of(rel) else {
                continue;
            };
            match dir.remove_file(OsStr::new(name)) {
                Ok(()) => {}
                Err(e) if is_absent(&e) => {}
                Err(e) => return Err(io_err(e, "unlink", rel)),
            }
        }
        let FreshTree { root, mut dirs, .. } = self;
        let mut created: Vec<String> = dirs.keys().cloned().collect();
        // Deepest first: a child's path is longer than its parent's.
        created.sort_by_key(|rel| std::cmp::Reverse(rel.matches('/').count()));
        for rel in created {
            // Close the directory before removing it (Windows will not
            // remove a directory that has an open handle).
            dirs.remove(&rel);
            let (parent, name) = match rel.rsplit_once('/') {
                Some((parent, name)) => (dirs.get(parent).unwrap_or(&root.root), name),
                None => (&root.root, rel.as_str()),
            };
            match parent.remove_dir(OsStr::new(name)) {
                Ok(()) => {}
                Err(e) if is_absent(&e) => {}
                Err(e) => return Err(io_err(e, "rmdir", &rel)),
            }
        }
        Ok(())
    }

    /// Close every held handle and give back the tree's root authority (a
    /// directory that is about to be renamed into place must have no open
    /// handles below it on Windows).
    pub fn finish(self) -> RootedDir<D> {
        self.root
    }
}

/// The process umask without changing it (`umask(2)` can only be read by
/// setting it, which races with other threads creating files): the `Umask:`
/// line of `/proc/self/status` (Linux 4.7 and later). `None` when it cannot
/// be read; every mode is then set again on the open handle.
#[cfg(target_os = "linux")]
fn process_umask() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("Umask:"))?;
    u32::from_str_radix(line.trim_start_matches("Umask:").trim(), 8).ok()
}

#[cfg(not(target_os = "linux"))]
fn process_umask() -> Option<u32> {
    None
}
