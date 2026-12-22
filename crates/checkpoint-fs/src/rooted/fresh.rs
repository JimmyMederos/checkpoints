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
//! - **Every directory is created once** ([`Self::create_dirs`]), with
//!   `mkdirat` (which never follows and fails on any existing name) in its
//!   parent's handle, then opened no-follow and `O_DIRECTORY`; its identity
//!   (device and inode) is recorded, and the forbidden identities and mount
//!   refusal of the authority the tree was made from apply to it. A
//!   directory is recorded BEFORE it is opened, so a failed open still leaves
//!   it to [`Self::discard`]. Creation walks the directories depth first and
//!   holds only the handles on the current path (at most one per path
//!   component), so a tree of any width never needs more descriptors than
//!   its depth.
//! - **Entries are written through a [`FreshDir`]** ([`Self::open_dir`]): the
//!   directory reopened from the tree's root in one no-follow, never-escaping
//!   open (`openat2(RESOLVE_NO_SYMLINKS|RESOLVE_BENEATH)` on Linux; a
//!   component walk where a mount refusal or forbidden identity applies)
//!   and refused unless it is the very inode this tree created. A writer
//!   holds one such handle at a time, so descriptors stay bounded by the
//!   number of writers, not the number of directories.
//! - **A file is created at its final name** with
//!   `O_CREAT|O_EXCL|O_WRONLY|O_NOFOLLOW|O_CLOEXEC` and its mode
//!   ([`DirHandle::create_file_with_mode`]): it can never open, truncate or
//!   write through an existing entry or a link. No staging name, no rename:
//!   the whole tree is what is staged, and the caller places it with one
//!   no-replace rename ([`RootedDir::rename_noreplace_into`]). A mode given
//!   is ALWAYS set again on the open handle (`fchmod`), after the bytes: the
//!   umask, and a default ACL (whose mask replaces the umask for group bits),
//!   both change what the create call produces, and a write strips setuid and
//!   setgid.
//! - **A link is created with `symlinkat`**: it fails on an existing name and
//!   stores the target verbatim, never resolved (A5).
//! - **Durability is one barrier** chosen by the caller: [`Self::sync_filesystem`]
//!   (`syncfs` on the tree's held root descriptor, which was opened before
//!   anything was written into it) where the platform has it, or a per-file
//!   sync at write time plus [`Self::sync_directories`] where it does not.
//! - **A failed build is removed by what it made** ([`Self::discard`]): the
//!   entries the caller wrote are unlinked by name in their reopened (and
//!   identity-checked) parents and the directories removed deepest first
//!   with `rmdir`, which cannot remove anything this tree did not account
//!   for. Anything else found there leaves the directory standing and the
//!   error says so.
//!
//! Once its directories exist the tree can be written from several threads
//! at once: [`Self::open_dir`] takes `&self`.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::io::{self, Write};

use checkpoint_format::CheckpointError;

use crate::backend::{DirHandle, HandleIdentity, NameSemantics};
use crate::error::io as io_err;
use crate::path::validate_rel_path;

use super::{is_absent, RootedDir, MODE_MASK};

/// A tree under construction in a directory this process created
/// exclusively. See the module docs.
pub struct FreshTree<D: DirHandle> {
    /// The tree's root: a child authority of the directory it was made in,
    /// carrying that authority's forbidden identities and mount refusal.
    root: RootedDir<D>,
    /// Every directory this tree created below its root, by root-relative
    /// path, and what is known of it.
    dirs: HashMap<String, Made>,
}

/// What a tree knows of a directory it created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Made {
    /// `mkdirat` succeeded; the open after it did not (nothing was written
    /// into it).
    Unopened,
    /// Opened no-follow and witnessed: this is the inode.
    Opened(HandleIdentity),
    /// The open found a forbidden identity at the name: never written
    /// through, never removed.
    Foreign,
}

/// One directory of a [`FreshTree`], open for creating entries in it (see
/// [`FreshTree::open_dir`]). Closed when dropped.
pub struct FreshDir<'t, D: DirHandle> {
    tree: &'t FreshTree<D>,
    rel: String,
    handle: Held<'t, D>,
}

enum Held<'t, D> {
    Root(&'t D),
    Owned(D),
}

impl<D> Held<'_, D> {
    fn get(&self) -> &D {
        match self {
            Held::Root(dir) => dir,
            Held::Owned(dir) => dir,
        }
    }
}

// Per thread: the tests of this crate run in parallel threads of one process,
// and a process-wide switch failed a sibling test's `create_dirs` with the
// injected EMFILE.
#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_OPEN_AFTER_MKDIR: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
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
        })
    }

    /// [`Self::create_fresh_tree`] for a workspace's tree: its root is made
    /// by [`Self::create_workspace_tree_root`].
    pub fn create_fresh_workspace_tree(&self, name: &str) -> Result<FreshTree<D>, CheckpointError> {
        let root = self.create_workspace_tree_root(name)?;
        Ok(FreshTree {
            root,
            dirs: HashMap::new(),
        })
    }

    /// Create a private, uniquely named directory `<prefix><pid>-<random>`
    /// in this directory and return its name and authority: the staging
    /// container a whole tree is built in before one rename places it. It is
    /// created with mode 0700 by the creating call itself (so it is never
    /// more open than that, even for an instant) and set to exactly 0700 on
    /// its held handle (the umask may have taken more). The name is OS
    /// randomness (no deterministic fallback); exclusivity rests on the
    /// creating syscall. Windows has no POSIX modes: the container gets the
    /// parent's inherited permissions there, and so does the tree, which
    /// keeps them when it is placed (`ckpt materialize`: a folder others may
    /// read stays one). A workspace's staging is private on Windows too
    /// ([`Self::create_private_child_root`]).
    pub fn create_private_dir(
        &self,
        prefix: &str,
    ) -> Result<(String, RootedDir<D>), CheckpointError> {
        let name = super::publication::staging_name(prefix.trim_end_matches('-'))?;
        // `staging_name` ends in `.tmp`, which is a file's suffix: drop it.
        let name = name.trim_end_matches(".tmp").to_string();
        let child = self.create_child_root_exclusive_with_mode(&name, 0o700)?;
        // Through the held handle (`.` of the new directory), never by name.
        #[cfg(unix)]
        if let Err(err) = child.root.chmod(OsStr::new("."), 0o700) {
            drop(child);
            let _ = self.remove_empty_dir(&name);
            return Err(io_err(err, "make staging private", &name));
        }
        Ok((name, child))
    }

    /// fsync THIS directory through the held handle, with no path resolved
    /// and no binding check: for a rename into it that has already happened
    /// and must be made durable whatever its name now is. `false` where
    /// the directory cannot be synced (some volumes on Windows; NTFS can).
    pub fn sync_held_directory(&self) -> Result<bool, CheckpointError> {
        self.root
            .sync_dir()
            .map_err(|e| io_err(e, "sync dir", "<root>"))
    }

    /// Sync each proper ancestor of `rel`, deepest first, through the
    /// guarded walk. These directories contain the path's directory entries.
    #[cfg(target_os = "macos")]
    pub fn sync_ancestor_directories(&self, mut rel: &str) -> Result<bool, CheckpointError> {
        let mut synced = true;
        // The entry for a newly created directory lives in its parent.
        while !rel.is_empty() {
            rel = rel.rsplit_once('/').map_or("", |(parent, _)| parent);
            synced &= self.sync_directory(rel)?;
        }
        Ok(synced)
    }

    /// Ensure every directory in `rels` exists for a durable publication,
    /// with one barrier per touched parent instead of one per directory
    /// (#82): every missing directory is created first, then each held
    /// parent that gained an entry (or whose entry was won in an
    /// `AlreadyExists` race) is fsynced once, deepest first, before the call
    /// returns and so before anything is placed in the new directories.
    ///
    /// Parents are told apart by the identity of the handle each `mkdir` ran
    /// under, not by path, so a parent replaced between walks gets its own
    /// barrier. If a `mkdir` fails part way, the directories already created
    /// still cross their barrier and stay, as creating them one at a time
    /// would have left them. If a barrier fails, every empty directory this
    /// call created is removed through the handle it was created under, so a
    /// retry re-runs `mkdir` and its barrier rather than trusting an unsynced
    /// entry. Existing directories incur zero extra fsyncs.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn ensure_dirs_for_publish(&self, rels: &[String]) -> Result<bool, CheckpointError> {
        // Held parents to sync: (identity, relative path for messages, handle).
        let mut parents: Vec<(HandleIdentity, String, D)> = Vec::new();
        // Directories this call created: (index of the parent they were
        // created under, name).
        let mut created: Vec<(usize, String)> = Vec::new();
        let mut failure = None;
        for rel in rels {
            let result = self.ensure_dir_all_inner(
                rel,
                |_, _| Ok(()),
                |parent, path, did_create| {
                    let (name, ancestors) = path.split_last().expect("mkdir has a child name");
                    let parent_rel = ancestors.join("/");
                    let held = parent.identity().and_then(|id| {
                        if let Some(index) = parents.iter().position(|(seen, _, _)| *seen == id) {
                            return Ok(index);
                        }
                        let handle = parent.try_clone()?;
                        parents.push((id, parent_rel.clone(), handle));
                        Ok(parents.len() - 1)
                    });
                    match held {
                        Ok(index) => {
                            if did_create {
                                created.push((index, name.clone()));
                            }
                            Ok(())
                        }
                        Err(err) => {
                            // Not held, so never synced: take back a
                            // directory this call just made.
                            if did_create {
                                let _ = parent.remove_dir(OsStr::new(name));
                            }
                            Err(io_err(err, "hold dir", label(&parent_rel)))
                        }
                    }
                },
            );
            if let Err(err) = result {
                failure = Some(err);
                break;
            }
        }
        // A new directory's entry lives in its parent; deeper parents first.
        let mut order: Vec<usize> = (0..parents.len()).collect();
        order.sort_by_key(|&index| {
            let rel = &parents[index].1;
            std::cmp::Reverse(if rel.is_empty() {
                0
            } else {
                rel.matches('/').count() + 1
            })
        });
        let mut synced = true;
        for index in order {
            let (_, parent_rel, parent) = &parents[index];
            match parent.sync_dir() {
                Ok(did_sync) => synced &= did_sync,
                Err(err) => {
                    for (owner, name) in created.iter().rev() {
                        let _ = parents[*owner].2.remove_dir(OsStr::new(name));
                    }
                    // The barrier failure is what made the directories
                    // untrustworthy, and one-at-a-time creation would have
                    // stopped on it before any later path: report it.
                    return Err(io_err(err, "sync dir", label(parent_rel)));
                }
            }
        }
        match failure {
            Some(err) => Err(err),
            None => Ok(synced),
        }
    }

    /// Ensure `rel` exists for a durable publication, fsyncing each created
    /// directory's held parent immediately after `mkdir` succeeds (and after
    /// verifying a directory created concurrently by an `AlreadyExists` race),
    /// before descending into or placing anything in the new directory.
    ///
    /// If the parent fsync fails after this call created the directory, the
    /// empty directory is removed via `rmdir` so a retry re-runs `mkdir` and
    /// its parent barrier rather than skipping it. Existing directories incur
    /// zero extra fsyncs.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn ensure_dir_all_for_publish(&self, rel: &str) -> Result<bool, CheckpointError> {
        let mut synced = true;
        self.ensure_dir_all_inner(
            rel,
            |_, _| Ok(()),
            |parent, path, created| {
                let (name, ancestors) = path.split_last().expect("mkdir has a child name");
                let parent_rel = ancestors.join("/");
                let label = if parent_rel.is_empty() {
                    "<root>"
                } else {
                    parent_rel.as_str()
                };
                match parent.sync_dir() {
                    Ok(did_sync) => {
                        synced &= did_sync;
                        Ok(())
                    }
                    Err(err) => {
                        if created {
                            // Remove the empty directory this call just created
                            // so a retry does not treat an unsynced shard as
                            // already durable. rmdir only removes empty dirs.
                            let _ = parent.remove_dir(OsStr::new(name));
                        }
                        Err(io_err(err, "sync dir", label))
                    }
                }
            },
        )?;
        Ok(synced)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn label(parent_rel: &str) -> &str {
    if parent_rel.is_empty() {
        "<root>"
    } else {
        parent_rel
    }
}

fn parent_and_name(rel: &str) -> (&str, &str) {
    match rel.rsplit_once('/') {
        Some((parent, name)) => (parent, name),
        None => ("", rel),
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

    /// Create the directory `rel`; see [`Self::create_dirs`].
    pub fn create_dir(&mut self, rel: &str) -> Result<(), CheckpointError> {
        self.create_dirs([rel])
    }

    /// Create every directory of `rels` (each one's parent must be the root,
    /// one of `rels`, or a directory this tree already created). Directories
    /// this tree already made are skipped; anything else at a name fails.
    /// Depth first, holding only the handles on the current path.
    pub fn create_dirs<'a>(
        &mut self,
        rels: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), CheckpointError> {
        let mut todo: Vec<Vec<&str>> = Vec::new();
        for rel in rels {
            validate_rel_path(rel)?;
            if !self.dirs.contains_key(rel) {
                todo.push(rel.split('/').collect());
            }
        }
        // Component order puts every directory right after its parent's
        // subtree begins: a depth-first walk.
        todo.sort();
        todo.dedup();
        let mut path: Vec<(String, D)> = Vec::new();
        for components in todo {
            let rel = components.join("/");
            let (parent_rel, name) = parent_and_name(&rel);
            while path.last().is_some_and(|(top, _)| top != parent_rel) {
                path.pop();
            }
            if path.is_empty() && !parent_rel.is_empty() {
                // A parent made by an earlier call: reopened, checked.
                let held = self.open_dir(parent_rel)?;
                let Held::Owned(handle) = held.handle else {
                    unreachable!("a non-root directory is owned");
                };
                path.push((parent_rel.to_string(), handle));
            }
            let parent = path.last().map(|(_, d)| d).unwrap_or(&self.root.root);
            let os = OsStr::new(name);
            parent
                .create_dir(os)
                .map_err(|e| io_err(e, "create directory", &rel))?;
            // Recorded before it is opened: a failed open still leaves it to
            // `discard`.
            self.dirs.insert(rel.clone(), Made::Unopened);
            #[cfg(test)]
            if FAIL_OPEN_AFTER_MKDIR.with(std::cell::Cell::get) {
                return Err(io_err(
                    io::Error::from_raw_os_error(24),
                    "open directory",
                    &rel,
                ));
            }
            let child = self
                .root
                .open_dir_step(parent, os)
                .map_err(|e| self.root.step_err(e, &rel))?;
            if let Err(err) = self.root.check_not_forbidden(&child, &rel) {
                self.dirs.insert(rel.clone(), Made::Foreign);
                return Err(err);
            }
            let identity = child
                .identity()
                .map_err(|e| io_err(e, "witness directory identity", &rel))?;
            self.dirs.insert(rel.clone(), Made::Opened(identity));
            path.push((rel, child));
        }
        Ok(())
    }

    /// Open the directory `rel` (`""` is the root) for creating entries in
    /// it: reopened from the tree's root without following any link or
    /// leaving the tree, and refused (`fs/fresh-tree-changed`) unless it is
    /// the inode this tree created there.
    pub fn open_dir(&self, rel: &str) -> Result<FreshDir<'_, D>, CheckpointError> {
        if rel.is_empty() {
            return Ok(FreshDir {
                tree: self,
                rel: String::new(),
                handle: Held::Root(&self.root.root),
            });
        }
        let Some(Made::Opened(identity)) = self.dirs.get(rel).copied() else {
            return Err(io_err(
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "the directory was not created in this tree",
                ),
                "find directory in fresh tree",
                rel,
            ));
        };
        let components = validate_rel_path(rel)?;
        let handle = if self.root.no_cross_mounts || !self.root.forbidden.is_empty() {
            let mut dir = self.root.root_handle_clone()?;
            for component in &components {
                dir = self
                    .root
                    .open_dir_step(&dir, OsStr::new(component))
                    .map_err(|e| self.root.step_err(e, rel))?;
            }
            dir
        } else {
            let names: Vec<&str> = components.iter().map(String::as_str).collect();
            self.root
                .root
                .open_path(&names)
                .map_err(|e| super::open_subdir_err(e, rel))?
        };
        let now = handle
            .identity()
            .map_err(|e| io_err(e, "witness directory identity", rel))?;
        if now != identity {
            return Err(checkpoint_format::error::refusal(
                "fs/fresh-tree-changed",
                format!(
                    "{rel:?} in the tree being built is no longer the directory it created \
                     there; nothing more is written into it"
                ),
                checkpoint_format::JsonObject::from([(
                    "path",
                    checkpoint_format::JsonValue::from(rel),
                )]),
            ));
        }
        Ok(FreshDir {
            tree: self,
            rel: rel.to_string(),
            handle: Held::Owned(handle),
        })
    }

    /// Create the regular file `rel` (its parent created in this tree); see
    /// [`FreshDir::write_file`]. Opens the parent for this one file.
    pub fn write_file(
        &self,
        rel: &str,
        bytes: &[u8],
        mode: Option<u32>,
        sync: bool,
    ) -> Result<(), CheckpointError> {
        self.open_dir(parent_and_name(rel).0)?
            .write_file(rel, bytes, mode, sync)
    }

    /// Create the symlink `rel` → `target`; see [`FreshDir::create_symlink`].
    pub fn create_symlink(&self, rel: &str, target: &str) -> Result<(), CheckpointError> {
        self.open_dir(parent_and_name(rel).0)?
            .create_symlink(rel, target)
    }

    /// fsync every directory this tree created, and its root (for platforms
    /// without [`Self::sync_filesystem`]). `false` where directories cannot
    /// be synced (Windows: the honest R5 answer).
    pub fn sync_directories(&self) -> Result<bool, CheckpointError> {
        let mut synced = true;
        let rels: Vec<&String> = self
            .dirs
            .iter()
            .filter(|(_, made)| matches!(made, Made::Opened(_)))
            .map(|(rel, _)| rel)
            .collect();
        for rel in rels {
            let dir = self.open_dir(rel)?;
            synced &= dir
                .handle
                .get()
                .sync_dir()
                .map_err(|e| io_err(e, "sync dir", rel))?;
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
    /// the caller wrote or tried to write; absent ones, and ones that are a
    /// directory this tree made, are skipped) by name in its reopened parent,
    /// then every directory this tree created, deepest first, with `rmdir`
    /// (never one whose open found a forbidden identity). The tree's root
    /// itself is left for the caller to remove from its parent (it is a name
    /// there). Stops at the first entry or directory that cannot be removed,
    /// which `rmdir` makes the case for anything this tree did not make.
    pub fn discard<'a>(
        self,
        entries: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), CheckpointError> {
        let mut by_parent: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for rel in entries {
            if self.dirs.contains_key(rel) || validate_rel_path(rel).is_err() {
                continue;
            }
            let (parent, name) = parent_and_name(rel);
            by_parent.entry(parent).or_default().push(name);
        }
        for (parent, names) in by_parent {
            let dir = match self.open_dir(parent) {
                Ok(dir) => dir,
                // A parent this tree never made (or could not open) holds
                // nothing of it.
                Err(err) if err.code != "fs/fresh-tree-changed" => continue,
                Err(err) => return Err(err),
            };
            for name in names {
                match dir.handle.get().remove_file(OsStr::new(name)) {
                    Ok(()) => {}
                    Err(e) if is_absent(&e) => {}
                    Err(e) => {
                        let rel = if parent.is_empty() {
                            name.to_string()
                        } else {
                            format!("{parent}/{name}")
                        };
                        return Err(io_err(e, "unlink", &rel));
                    }
                }
            }
        }
        let mut created: Vec<(&String, Made)> =
            self.dirs.iter().map(|(rel, made)| (rel, *made)).collect();
        // Deepest first: a child has more components than its parent.
        created.sort_by_key(|(rel, _)| std::cmp::Reverse(rel.matches('/').count()));
        for (rel, made) in created {
            if made == Made::Foreign {
                continue;
            }
            let (parent, name) = parent_and_name(rel);
            let dir = self.open_dir(parent)?;
            match dir.handle.get().remove_dir(OsStr::new(name)) {
                Ok(()) => {}
                Err(e) if is_absent(&e) => {}
                Err(e) => return Err(io_err(e, "rmdir", rel)),
            }
        }
        Ok(())
    }

    /// Give back the tree's root authority (no other handle of the tree is
    /// held between calls, so the tree can be renamed into place, which
    /// Windows refuses while a handle inside it is open).
    pub fn finish(self) -> RootedDir<D> {
        self.root
    }
}

impl<D: DirHandle> FreshDir<'_, D> {
    /// The directory's root-relative path (`""` is the root).
    pub fn rel(&self) -> &str {
        &self.rel
    }

    /// The last component of `rel`, refused unless `rel` is a valid path
    /// whose parent is this directory.
    fn name_in<'r>(&self, rel: &'r str) -> Result<&'r str, CheckpointError> {
        validate_rel_path(rel)?;
        let (parent, name) = parent_and_name(rel);
        if parent != self.rel {
            return Err(crate::error::path_invalid(
                rel,
                "not an entry of the directory it is written through",
            ));
        }
        Ok(name)
    }

    /// Create the regular file `rel` (an entry of this directory) with
    /// `bytes`, exclusively and at its final name, with `mode` (masked to
    /// [`MODE_MASK`] and set again on the open handle after the bytes, since
    /// a write strips setuid and setgid) when given. `sync`
    /// flushes the file before it is closed, for a platform where the tree
    /// cannot be made durable in one barrier. A partly written file stays
    /// where it is: [`FreshTree::discard`] removes it.
    pub fn write_file(
        &self,
        rel: &str,
        bytes: &[u8],
        mode: Option<u32>,
        sync: bool,
    ) -> Result<(), CheckpointError> {
        self.write_file_at(rel, bytes, mode, sync, None)
    }

    /// [`Self::write_file`], with the file's modification time set to
    /// `mtime` (on the open handle, after the bytes are written) when given.
    pub fn write_file_at(
        &self,
        rel: &str,
        bytes: &[u8],
        mode: Option<u32>,
        sync: bool,
        mtime: Option<std::time::SystemTime>,
    ) -> Result<(), CheckpointError> {
        self.write_file_open(rel, bytes, mode, sync, mtime)
            .map(drop)
    }

    /// [`Self::write_file_at`], returning the file's metadata from an
    /// `fstat` of the descriptor its bytes were written through, taken after
    /// every change this makes to it (mode, bytes, mtime, sync): the stat of
    /// exactly the inode that holds these bytes, as it is left, whatever the
    /// name `rel` holds by the time anyone looks. `ws new` builds the git
    /// index from it (HAZARDS H146).
    pub fn write_file_at_stat(
        &self,
        rel: &str,
        bytes: &[u8],
        mode: Option<u32>,
        sync: bool,
        mtime: Option<std::time::SystemTime>,
    ) -> Result<std::fs::Metadata, CheckpointError> {
        let file = self.write_file_open(rel, bytes, mode, sync, mtime)?;
        file.metadata().map_err(|e| io_err(e, "stat file", rel))
    }

    /// The work of [`Self::write_file_at`], handing back the still-open file.
    fn write_file_open(
        &self,
        rel: &str,
        bytes: &[u8],
        mode: Option<u32>,
        sync: bool,
        mtime: Option<std::time::SystemTime>,
    ) -> Result<std::fs::File, CheckpointError> {
        let os = OsStr::new(self.name_in(rel)?);
        let dir = self.handle.get();
        let mut file = match mode {
            Some(mode) => dir.create_file_with_mode(os, mode & MODE_MASK),
            None => dir.create_staging(os),
        }
        .map_err(|e| io_err(e, "create file", rel))?;
        file.write_all(bytes)
            .map_err(|e| io_err(e, "write file", rel))?;
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(mode & MODE_MASK))
                .map_err(|e| io_err(e, "chmod file", rel))?;
        }
        if let Some(mtime) = mtime {
            file.set_times(std::fs::FileTimes::new().set_modified(mtime))
                .map_err(|e| io_err(e, "set file time", rel))?;
        }
        if sync {
            crate::barriers::file();
            file.sync_all().map_err(|e| io_err(e, "sync file", rel))?;
        }
        let _ = self.tree;
        Ok(file)
    }

    /// Create the symlink `rel` (an entry of this directory) → `target`. The
    /// target is stored verbatim and never resolved (A5); an existing entry
    /// at `rel` is an error, never replaced.
    pub fn create_symlink(&self, rel: &str, target: &str) -> Result<(), CheckpointError> {
        let name = self.name_in(rel)?;
        self.handle
            .get()
            .create_symlink(OsStr::new(target), OsStr::new(name))
            .map_err(|e| {
                if e.kind() == io::ErrorKind::Unsupported {
                    crate::error::link_unsupported(rel)
                } else {
                    io_err(e, "create symlink", rel)
                }
            })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod fresh_tests {
    use super::FAIL_OPEN_AFTER_MKDIR;

    /// Review item 1 (side bug): a directory whose `mkdirat` succeeded and
    /// whose open then failed was not recorded, so `discard` could not empty
    /// the tree and the staging stayed. It is recorded before the open.
    #[test]
    fn a_directory_whose_open_fails_is_still_removed_by_discard() {
        let base = std::env::temp_dir().join(format!("ckpt-fresh-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let _guard = checkpoint_testdir::TestDir::adopt(&base);
        let root = crate::StdRootedDir::open(&base).unwrap();
        let mut tree = root.create_fresh_tree("t").unwrap();
        tree.create_dirs(["a"]).unwrap();
        FAIL_OPEN_AFTER_MKDIR.with(|fail| fail.set(true));
        let failed = tree.create_dirs(["a/b", "c"]);
        FAIL_OPEN_AFTER_MKDIR.with(|fail| fail.set(false));
        assert!(failed.is_err());
        assert!(base.join("t/a/b").is_dir(), "mkdirat ran");
        tree.discard(Vec::<&str>::new()).unwrap();
        assert_eq!(std::fs::read_dir(base.join("t")).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The stat `write_file_at_stat` hands back is taken after the file's
    /// last change: what `lstat` of the placed name says (the git index
    /// claims it, HAZARDS H146), the mode and pinned mtime included.
    #[test]
    fn the_stat_of_a_written_file_is_what_lstat_sees_after() {
        use std::os::unix::fs::MetadataExt;
        let base =
            std::env::temp_dir().join(format!("ckpt-fresh-stat-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let _guard = checkpoint_testdir::TestDir::adopt(&base);
        let root = crate::StdRootedDir::open(&base).unwrap();
        let mut tree = root.create_fresh_tree("t").unwrap();
        tree.create_dirs(["d"]).unwrap();
        let pinned = std::time::UNIX_EPOCH + std::time::Duration::new(1_700_000_000, 999_999_999);
        let dir = tree.open_dir("d").unwrap();
        let got = dir
            .write_file_at_stat("d/x", b"hello", Some(0o755), false, Some(pinned))
            .unwrap();
        drop(dir);
        let after = std::fs::symlink_metadata(base.join("t/d/x")).unwrap();
        assert!(got.file_type().is_file());
        assert_eq!(got.mode() & 0o777, 0o755);
        assert_eq!(got.len(), 5);
        assert_eq!(
            (got.mtime(), got.mtime_nsec()),
            (1_700_000_000, 999_999_999)
        );
        for (what, a, b) in [
            ("ino", got.ino(), after.ino()),
            ("dev", got.dev(), after.dev()),
            ("mode", u64::from(got.mode()), u64::from(after.mode())),
            ("size", got.size(), after.size()),
            ("mtime", got.mtime() as u64, after.mtime() as u64),
            (
                "mtime_nsec",
                got.mtime_nsec() as u64,
                after.mtime_nsec() as u64,
            ),
            ("ctime", got.ctime() as u64, after.ctime() as u64),
            (
                "ctime_nsec",
                got.ctime_nsec() as u64,
                after.ctime_nsec() as u64,
            ),
        ] {
            assert_eq!(a, b, "{what}");
        }
        drop(tree);
        let _ = std::fs::remove_dir_all(&base);
    }
}
