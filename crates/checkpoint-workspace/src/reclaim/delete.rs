//! Deleting a tree through its open directory handle, and only what is known.
//!
//! Never `rm -rf` by path string. The tree to delete is held as a
//! [`PlatformRootedDir`] (its identity witnessed when it was opened), and
//! every removal is a single-component, handle-relative, no-follow call
//! through the `checkpoint-fs` authority: each subdirectory is entered with
//! `open_child_root_no_xdev` (no-follow on its name, identity pinned, and the
//! kernel itself refusing to cross into a mount, a same-filesystem bind
//! mount included) and its entries are unlinked by name, so a directory
//! swapped for a symlink while the delete runs refuses instead of
//! redirecting the delete, and a symlink is removed as a link and its target
//! is never entered. A directory is removed only when empty (`rmdir`), so the
//! kernel's refusal is the last guard against deleting anything that was not
//! looked at.
//!
//! # Only what is known
//!
//! The rescue proves a snapshot of the tree; the delete runs afterwards. A
//! process that kept writing in the tree between the two would have its
//! newest files deleted unsaved. So the delete is not "everything beneath
//! this directory": it removes only what it can account for. Every file it
//! unlinks is either
//!
//! - in the verified rescue (a [`Known`] manifest), with a stat identity (size,
//!   mtime, ctime, inode and the rest of the walk's stamp) that still matches
//!   what was verified AND bytes that are the ones the rescue holds, read on
//!   the handle the unlink acts on right before it; or
//! - inside a region the plan measured as not saved on purpose: an ignored
//!   root, or protected version-control metadata the plan already approved.
//!
//! Anything else, a file that was not there when the tree was verified or a
//! known file that changed, stops the delete with `ws/changed-after-verify`
//! and removes nothing further. Directories carry no data of their own (the
//! save records none) and are removed when they are empty, so an empty
//! directory created late costs nothing.
//!
//! # The last look is at the content (H75)
//!
//! A stat identity that has not moved is NOT proof that the bytes have not:
//! a program that stores through a writable shared mapping into a page that
//! is already dirty makes no system call, and neither time moves. So the
//! stamp only lets a difference be seen without a read. Every project-data
//! entry is then removed through the guarded removal the restore executor
//! uses (`remove_entry_no_xdev_guarded`, H74/H76): it is moved aside to a
//! private name, looked at THERE through the open handle (a file's length and
//! SHA-256 against the digest the rescue manifest holds for the path, a
//! link's target against the rescued one), and only then unlinked. A path
//! with no digest, other bytes, or a read that fails is put back and stops
//! the delete. Cost: one read of every saved file at delete time. What
//! remains is H76's residual on Linux (a program that already holds the file
//! open for writing, a descriptor or a mapping, and writes after the read has
//! passed the range it writes and before the unlink returns) and H101's, on
//! the private name itself.
//!
//! Directories the owner made read-only (Go's module cache is the common
//! case) cannot have their entries removed; the owner bits are restored
//! through the parent's no-follow chmod first. Names that are not UTF-8
//! cannot be spelled to the authority and fail the delete loudly: the tree
//! stays in the trash area, the record says so, and nothing is silently
//! skipped.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};

use checkpoint_capture::{StatStamp, WalkEntryKind};
use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{EntryKind, EntryMeta, Existing, HandleIdentity, PlatformRootedDir};

use crate::observe::{is_aside_name, Walked};

/// What the delete may remove.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Removed {
    pub files: u64,
    pub dirs: u64,
    /// Bytes of regular files unlinked.
    pub bytes: u64,
}

/// How a verified file is recognised again right before it is unlinked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Witness {
    /// The walk's stat tuple (size, mtime, ctime, birth time, inode, device,
    /// mode): different means the file was written, replaced or re-linked,
    /// seen without a read. Equal proves nothing about the bytes (a store
    /// through a mapping moves no time, H75), so `hash`, the digest the
    /// rescue manifest holds for the path, is compared with the content on
    /// the handle before every unlink (see [`held_is_rescued`]). No digest,
    /// no delete.
    Stamp {
        stamp: StatStamp,
        hash: Option<String>,
    },
    /// A link, recognised by its target.
    Link { target: String },
    /// Where the platform gives no stat tuple (Windows): the content hash the
    /// rescue manifest holds for the path, re-computed on the file itself.
    Content { hash: String, size: u64 },
}

/// The accounting a delete is held to: the verified files and the regions
/// that are removed without rescue. Built from the walk that proved the
/// rescue, never from anything the delete itself finds.
#[derive(Debug, Clone, Default)]
pub struct Known {
    files: HashMap<String, Witness>,
    /// Ignored roots: removed without rescue, the plan measured their size.
    ignored: HashSet<String>,
    /// Protected metadata roots (the root's own `.git`, the marker): removed
    /// without rescue, the plan's checks approved them.
    protected: HashSet<String>,
    /// Remove anything, with no accounting: only for a directory whose
    /// contents are disposable by nature (see [`remove_contents`]).
    unrestricted: bool,
    /// Remove ONLY the ignored roots (see [`Known::ignored_only`]): project
    /// data, protected metadata and the directories that hold them stay.
    only_ignored: bool,
    /// Remove only a chosen set of verified files (see [`Known::selected`]).
    selected: Option<Selection>,
}

/// What a selective removal (a recycle) removes and keeps.
#[derive(Debug, Clone, Default)]
struct Selection {
    /// Project-data paths to remove, each through the last look.
    remove: HashSet<String>,
    /// Directories that stay even when they are left empty.
    keep_dirs: HashSet<String>,
}

impl Known {
    /// The accounting for a tree that was just proven against its rescue.
    /// `hashes` maps a path to the digest the rescue manifest holds for it:
    /// the content every file is compared with, on its handle, before it is
    /// unlinked (H75). A file with no digest stops the delete rather than
    /// being removed blind.
    pub fn from_walk(walked: &Walked, hashes: &HashMap<String, String>) -> Known {
        let mut known = Known::default();
        for entry in &walked.entries {
            let witness = match &entry.kind {
                WalkEntryKind::Link { target } => Some(Witness::Link {
                    target: target.clone(),
                }),
                WalkEntryKind::File { size, .. } => match entry.stamp {
                    Some(stamp) => Some(Witness::Stamp {
                        stamp,
                        hash: hashes.get(&entry.path).cloned(),
                    }),
                    None => hashes.get(&entry.path).map(|hash| Witness::Content {
                        hash: hash.clone(),
                        size: *size,
                    }),
                },
            };
            if let Some(witness) = witness {
                known.files.insert(entry.path.clone(), witness);
            }
        }
        known.ignored = walked
            .ignored_roots
            .iter()
            .map(|r| r.path.clone())
            .collect();
        // Only the protected metadata the plan approved is removable: the
        // root's own `.git`/`.jj`/`.sl` (the version-control probe decided
        // those) and a workspace marker (registry metadata, not history). A
        // nested repository or store the walk meets now was not there when
        // the plan looked, and its history is in no rescue.
        known.protected = walked
            .protected
            .iter()
            .filter(|path| {
                matches!(path.as_str(), ".git" | ".jj" | ".sl")
                    || path.rsplit('/').next() == Some(crate::registry::MARKER_FILE)
            })
            .cloned()
            .collect();
        known
    }

    /// The same accounting, limited to the ignored roots: what a stale
    /// reclaim frees when it quarantines a tree (docs/HAZARDS.md, Agent-box
    /// reclaim, step 4). The walk enters only directories on the way to an
    /// ignored root; every file outside one, the root `.git`, the marker and
    /// every directory that is not itself ignored are left exactly as they
    /// are, and the before-`.git` gate is never asked (nothing of the
    /// repository is touched). Inside an ignored root the usual refusals
    /// stand: a store, a bare repository or version-control metadata that
    /// appeared there since the plan stops the walk.
    pub fn ignored_only(&self) -> Known {
        Known {
            files: HashMap::new(),
            ignored: self.ignored.clone(),
            protected: HashSet::new(),
            unrestricted: false,
            only_ignored: true,
            selected: None,
        }
    }

    /// The same accounting, limited to removing `remove` (a recycle, see
    /// [`crate::recycle`]): each of those files goes only through the last
    /// look at its content (H75), exactly as in [`remove_known`]; every other
    /// verified file stays, and must still carry the stamp it was verified
    /// with (a first look, without a read: a write after the proof stops the
    /// removal); a file the accounting does not know (written after the
    /// proof) stops it too, and is kept. Ignored roots and protected
    /// metadata are never entered: they stay as they are. A directory is
    /// removed only when it is left empty and is not in `keep_dirs` (`rmdir`
    /// cannot remove content); its mode is never changed.
    pub fn selected(&self, remove: HashSet<String>, keep_dirs: HashSet<String>) -> Known {
        Known {
            files: self.files.clone(),
            ignored: self.ignored.clone(),
            protected: self.protected.clone(),
            unrestricted: false,
            only_ignored: false,
            selected: Some(Selection { remove, keep_dirs }),
        }
    }

    /// Does an ignored root lie at or beneath `rel`?
    fn leads_to_ignored(&self, rel: &str) -> bool {
        self.ignored.iter().any(|root| {
            root == rel
                || root
                    .strip_prefix(rel)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    }

    fn unrestricted() -> Known {
        Known {
            unrestricted: true,
            ..Known::default()
        }
    }

    fn region(&self, rel: &str, inherited: Region) -> Region {
        if inherited != Region::Data {
            inherited
        } else if self.ignored.contains(rel) {
            Region::Ignored
        } else if self.protected.contains(rel) {
            Region::Protected
        } else {
            Region::Data
        }
    }
}

/// Where in the verified tree an entry sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Region {
    /// Project data: only verified files may go.
    Data,
    /// Beneath an ignored root.
    Ignored,
    /// Beneath protected metadata.
    Protected,
}

fn failure(why: String, path: &str) -> CheckpointError {
    refusal(
        "ws/delete-failed",
        why,
        JsonObject::from([("path", JsonValue::from(path))]),
    )
}

/// The delete found something it cannot account for. Nothing further is
/// removed; the tree stays in the trash and the next run re-verifies it.
/// (The engine adds what to do about it.)
fn changed(rel: &str, what: &str) -> CheckpointError {
    refusal(
        "ws/changed-after-verify",
        format!("{rel} {what}"),
        JsonObject::from([("path", JsonValue::from(rel))]),
    )
}

/// What to say about the private aside names `found` in the tree at `tree`
/// (see [`crate::observe::aside_names`]).
pub(crate) fn aside_message(found: &[String], tree: &std::path::Path) -> String {
    format!(
        "{} entr{} in {} carr{} the private name a removal or a restore moves a file to \
             before it unlinks or replaces it: {}. It may hold the only copy of what was \
             there, and its original name is recorded nowhere, so nothing saves or deletes \
             it. Look at each one: rename it back to the name it had (or move it out of the \
             tree), then run the reclaim again",
        found.len(),
        if found.len() == 1 { "y" } else { "ies" },
        tree.display(),
        if found.len() == 1 { "ies" } else { "y" },
        found
            .iter()
            .take(5)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Remove what `known` accounts for beneath `dir` (not `dir` itself).
/// `after_each` is called with the running count of removed entries after
/// every removal; it is where the crash seam sits.
///
/// A subdirectory that is a mount point of any kind (a bind mount, tmpfs,
/// container volume) is never entered: the kernel refuses the open
/// (`RESOLVE_NO_XDEV`) and the delete fails `ws/delete-failed`, leaving
/// everything not yet removed where it is (`rm --one-file-system` refuses to
/// cross; this refuses to continue, because silently skipping would leave a
/// half-deleted tree that reports success). A kernel that cannot refuse is
/// itself a failure: the delete does not go on without the guarantee.
pub fn remove_known(
    dir: &PlatformRootedDir,
    known: &Known,
    after_each: &mut dyn FnMut(u64),
) -> Result<Removed, CheckpointError> {
    remove_known_gated(dir, known, after_each, &mut || Ok(()))
}

/// [`remove_known`] that removes the root `.git` LAST and asks `before_git`
/// first. Everything else in the tree is deleted before the repository is
/// touched; then `before_git` takes one more look at the history (a commit or
/// a stash made while the rest was being deleted lives in `.git`, which is
/// still whole), and an error from it stops the delete with `.git` standing.
/// The one window left is the deletion of `.git` itself.
pub fn remove_known_gated(
    dir: &PlatformRootedDir,
    known: &Known,
    after_each: &mut dyn FnMut(u64),
    before_git: &mut dyn FnMut() -> Result<(), CheckpointError>,
) -> Result<Removed, CheckpointError> {
    remove_with(
        dir,
        known,
        after_each,
        &|parent, child| parent.device == child.device,
        before_git,
    )
}

/// [`remove_known`] with the volume comparison supplied: `same_volume`
/// gets the parent's and the child's directory identities. Production uses
/// device equality; a test that cannot mount anything injects a verdict.
fn remove_with(
    dir: &PlatformRootedDir,
    known: &Known,
    after_each: &mut dyn FnMut(u64),
    same_volume: &dyn Fn(HandleIdentity, HandleIdentity) -> bool,
    before_git: &mut dyn FnMut() -> Result<(), CheckpointError>,
) -> Result<Removed, CheckpointError> {
    let mut walk = Walk {
        removed: Removed::default(),
        after_each,
        same_volume,
        before_git,
    };
    remove_into(dir, "", Region::Data, known, &mut walk)?;
    Ok(walk.removed)
}

/// Is this root entry the repository's own (`.git`, compared without ASCII
/// case as a case-insensitive volume would)?
fn is_git_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|n| n.eq_ignore_ascii_case(".git"))
}

/// What a delete carries down the tree: its running count and the three
/// callbacks (progress, the volume comparison, the gate before `.git`).
struct Walk<'a> {
    removed: Removed,
    after_each: &'a mut dyn FnMut(u64),
    same_volume: &'a dyn Fn(HandleIdentity, HandleIdentity) -> bool,
    before_git: &'a mut dyn FnMut() -> Result<(), CheckpointError>,
}

/// Remove EVERYTHING beneath `dir`, with no accounting. The same mechanics as
/// [`remove_known`] (handle-relative, no-follow, never across a mount) but
/// none of its refusal to remove what it cannot account for. Only for a
/// directory whose contents are disposable by nature (git's administrative
/// directory for a worktree that is gone), and for the tests of how the delete
/// walks. Never for a user's tree: that is [`remove_known`].
pub fn remove_contents(
    dir: &PlatformRootedDir,
    after_each: &mut dyn FnMut(u64),
) -> Result<Removed, CheckpointError> {
    remove_known(dir, &Known::unrestricted(), after_each)
}

/// [`remove_contents`] with the volume comparison supplied.
pub fn remove_contents_with(
    dir: &PlatformRootedDir,
    after_each: &mut dyn FnMut(u64),
    same_volume: &dyn Fn(HandleIdentity, HandleIdentity) -> bool,
) -> Result<Removed, CheckpointError> {
    remove_with(
        dir,
        &Known::unrestricted(),
        after_each,
        same_volume,
        &mut || Ok(()),
    )
}

/// Can `meta` (the entry's stat right now, by name) still be the one
/// `witness` verified? A first look that sees a write, a replacement or a
/// re-link without reading anything. `true` is NOT proof: the content is
/// compared on the handle afterwards ([`held_is_rescued`]).
fn may_be_verified(meta: &EntryMeta, witness: &Witness) -> bool {
    match witness {
        Witness::Stamp { stamp, .. } => {
            if meta.kind != EntryKind::File {
                return false;
            }
            let Some(now) = meta
                .facts
                .and_then(|facts| StatStamp::from_facts(meta.len, &facts))
            else {
                return false;
            };
            // Different only in the change time: the time moves when ANOTHER
            // NAME of a hard link is unlinked (or on a chmod), which says
            // nothing about the content; the content check settles it.
            now == *stamp || stamp.same_apart_from_ctime(&now)
        }
        Witness::Link { .. } => meta.kind == EntryKind::Symlink,
        Witness::Content { size, .. } => meta.kind == EntryKind::File && meta.len == *size,
    }
}

/// THE LAST LOOK, on the entry the unlink acts on (moved aside to a private
/// name by `remove_entry_no_xdev_guarded`): `Ok` only if it is what the rescue
/// holds. A regular file must have the rescued length and SHA-256, read
/// through the open handle; a link the rescued target. A file the rescue has
/// no digest for, other bytes, or a length or read that fails is a refusal,
/// never a pass. `seen` records that there was an entry to remove.
fn held_is_rescued(
    rel: &str,
    existing: Existing<'_>,
    witness: &Witness,
    seen: &Cell<bool>,
) -> Result<(), CheckpointError> {
    let differs = || {
        changed(
            rel,
            "differs from the file that was rescued (its content, read just before the unlink, \
             is not what the rescue holds: it was written, replaced or re-linked after the tree \
             was verified)",
        )
    };
    let (file, want_hash, want_size) = match (existing, witness) {
        // Gone since the listing: that is the goal.
        (Existing::Absent, _) => return Ok(()),
        (Existing::Link(now), Witness::Link { target }) => {
            if now != Some(target.as_str()) {
                return Err(differs());
            }
            seen.set(true);
            return Ok(());
        }
        (Existing::File(file), Witness::Stamp { stamp, hash }) => {
            (file, hash.as_deref(), stamp.size())
        }
        (Existing::File(file), Witness::Content { hash, size }) => {
            (file, Some(hash.as_str()), *size)
        }
        _ => return Err(differs()),
    };
    let Some(want_hash) = want_hash else {
        return Err(changed(
            rel,
            "has no digest in the rescue manifest, so its content cannot be compared with the \
             rescue before the unlink",
        ));
    };
    match file.metadata() {
        Ok(stat) if stat.len() == want_size => {}
        _ => return Err(differs()),
    }
    let Ok(now) = checkpoint_reconcile::execute::hash_open_file(file) else {
        return Err(changed(
            rel,
            "could not be read to compare its content with the rescue just before the unlink",
        ));
    };
    let mut hex = String::with_capacity(64);
    for byte in now {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    if hex != want_hash {
        return Err(differs());
    }
    seen.set(true);
    Ok(())
}

fn remove_into(
    dir: &PlatformRootedDir,
    shown: &str,
    inherited: Region,
    known: &Known,
    w: &mut Walk<'_>,
) -> Result<(), CheckpointError> {
    let mut entries = dir.root_entries()?;
    // At the tree's root the repository's own `.git` goes LAST, behind the
    // gate (see `remove_known_gated`).
    let at_root = shown.is_empty();
    if at_root {
        entries.sort_by_key(|e| is_git_name(&e.name));
    }
    // A Checkpoints store that appeared beneath an ignored root after the plan
    // looked: its checkpoints exist nowhere else.
    if inherited == Region::Ignored && !known.unrestricted && {
        let named = || {
            entries
                .iter()
                .filter_map(|e| Some((e.name.to_str()?, e.kind == EntryKind::Dir)))
        };
        crate::observe::looks_like_store(named()) || crate::observe::looks_like_bare_repo(named())
    } {
        return Err(changed(
            shown.trim_start_matches('/'),
            "is a Checkpoints store or a bare repository inside an ignored directory, and \
             appeared after the plan found none",
        ));
    }
    for entry in entries {
        let Some(name) = entry.name.to_str() else {
            return Err(failure(
                format!(
                    "{shown}/{} is not a UTF-8 name and cannot be removed by the rooted \
                     authority",
                    entry.name.to_string_lossy()
                ),
                shown,
            ));
        };
        let here = format!("{shown}/{name}");
        let rel = here.trim_start_matches('/');
        // A file left at a private name by a removal or a restore that
        // stopped, in any region: an ignore rule such as `*.tmp` must never
        // make it disposable (H136). The listing was taken before this
        // directory's own removals, so their private names are not in it.
        if is_aside_name(name) && !known.unrestricted {
            return Err(refusal(
                "ws/aside-entry",
                format!(
                    "{rel} carries the private name a removal or a restore moves a file to; \
                     it may hold the only copy of what was there, and its original name is \
                     recorded nowhere, so it was not deleted. Rename it back to the name it \
                     had (or move it out of the tree), then run the reclaim again"
                ),
                JsonObject::from([("path", JsonValue::from(rel))]),
            ));
        }
        let region = known.region(rel, inherited);
        // Selective: ignored roots and protected metadata are carried as they
        // are, never entered.
        if known.selected.is_some() && region != Region::Data {
            continue;
        }
        // Ignored-only: everything that is not an ignored root, or on the way
        // to one, is left alone (and so is the repository: no gate).
        if known.only_ignored && region != Region::Ignored && !known.leads_to_ignored(rel) {
            continue;
        }
        if at_root && is_git_name(&entry.name) && !known.unrestricted && !known.only_ignored {
            (w.before_git)()?;
        }
        if region == Region::Ignored
            && crate::observe::is_metadata_name(name)
            && !known.unrestricted
        {
            return Err(changed(
                rel,
                "is version-control or workspace metadata inside an ignored directory, and \
                 appeared after the plan found none",
            ));
        }
        let kind = match entry.kind {
            EntryKind::Unknown => match dir.metadata(name)? {
                Some(meta) => meta.kind,
                // Gone since the listing: that is the goal.
                None => continue,
            },
            other => other,
        };
        if kind == EntryKind::Dir {
            let child = match dir.open_child_root_no_xdev(name) {
                Ok(child) => child,
                Err(first) if first.code == "fs/mount-boundary" => {
                    return Err(failure(
                        format!(
                            "{here} is a mount point (the kernel refused to enter it); it was \
                             not entered and nothing in it was touched"
                        ),
                        &here,
                    ));
                }
                Err(first) if first.code == "fs/mount-guard-unavailable" => {
                    return Err(failure(
                        format!("{here}: {}; nothing in it was touched", first.message),
                        &here,
                    ));
                }
                Err(first) => {
                    // A directory without owner rwx cannot be opened or
                    // emptied: restore the owner bits through the parent's
                    // no-follow chmod, then try once more.
                    let Some(meta) = dir.metadata(name)? else {
                        // Removed by another run finishing the same
                        // reclaim: that is the goal.
                        continue;
                    };
                    // Ignored-only never changes a project directory's
                    // mode (directory modes are not in the rescue: H10).
                    if (known.only_ignored && region != Region::Ignored) || known.selected.is_some()
                    {
                        return Err(first);
                    }
                    match meta.mode {
                        Some(mode) => {
                            dir.chmod_dir(name, mode | 0o700)?;
                            dir.open_child_root_no_xdev(name).map_err(|_| first)?
                        }
                        None => return Err(first),
                    }
                }
            };
            if !(w.same_volume)(dir.identity(), child.identity()) {
                return Err(failure(
                    format!(
                        "{here} is on a different volume than the tree (a mount point); it was \
                         not entered and nothing in it was touched"
                    ),
                    &here,
                ));
            }
            let keeps_mode =
                (known.only_ignored && region != Region::Ignored) || known.selected.is_some();
            if let Some(mode) = dir.metadata(name)?.and_then(|meta| meta.mode) {
                if mode & 0o700 != 0o700 && !keeps_mode {
                    dir.chmod_dir(name, mode | 0o700)?;
                }
            }
            remove_into(&child, &here, region, known, w)?;
            drop(child);
            // Selective: an emptied directory the result does not need goes
            // (`rmdir` refuses one that still holds anything: kept).
            if let Some(selection) = &known.selected {
                if !selection.keep_dirs.contains(rel) && dir.remove_empty_dir(name).is_ok() {
                    w.removed.dirs += 1;
                }
                (w.after_each)(w.removed.files + w.removed.dirs);
                continue;
            }
            // Ignored-only: a directory on the way to an ignored root is
            // project structure, kept even when it is left empty.
            if known.only_ignored && region != Region::Ignored {
                (w.after_each)(w.removed.files + w.removed.dirs);
                continue;
            }
            match dir.remove_empty_dir(name) {
                Ok(()) => w.removed.dirs += 1,
                // Gone already (another run finishing the same reclaim).
                Err(_) if dir.metadata(name)?.is_none() => {}
                Err(err) => {
                    return Err(failure(format!("{here}: {}", err.message), &here));
                }
            }
        } else {
            let meta = match dir.metadata(name)? {
                Some(meta) => meta,
                // Gone since the listing: that is the goal.
                None => continue,
            };
            if known.only_ignored && region != Region::Ignored {
                continue;
            }
            if let Some(selection) = &known.selected {
                match known.files.get(rel) {
                    None => {
                        return Err(changed(
                            rel,
                            "is not in the rescue (it was written after the tree was proven); \
                             it was kept",
                        ))
                    }
                    Some(witness) if !may_be_verified(&meta, witness) => {
                        return Err(changed(
                            rel,
                            "differs from the file that was rescued (it was written, replaced \
                             or re-linked after the tree was proven); it was kept",
                        ))
                    }
                    Some(_) if !selection.remove.contains(rel) => continue,
                    Some(_) => {}
                }
            }
            let mut data_witness = None;
            if region == Region::Data && !known.unrestricted {
                // Project data: only a file the rescue holds, unchanged.
                match known.files.get(rel) {
                    None => {
                        return Err(changed(
                            rel,
                            "is not in the rescue (it was created after the tree was verified)",
                        ))
                    }
                    Some(witness) => {
                        if !may_be_verified(&meta, witness) {
                            return Err(changed(
                                rel,
                                "differs from the file that was rescued (it was written, \
                                 replaced or re-linked after the tree was verified)",
                            ));
                        }
                        data_witness = Some(witness);
                    }
                }
            }
            let len = match meta.kind {
                EntryKind::File => meta.len,
                _ => 0,
            };
            match data_witness {
                // Project data goes only through the last look at its
                // content, on the entry the unlink removes (H75).
                Some(witness) => {
                    let seen = Cell::new(false);
                    dir.remove_entry_no_xdev_guarded(name, &|existing| {
                        held_is_rescued(rel, existing, witness, &seen)
                    })
                    .map_err(|err| {
                        if err.code == "ws/changed-after-verify" {
                            err
                        } else {
                            failure(format!("{here}: {}", err.message), &here)
                        }
                    })?;
                    if !seen.get() {
                        // Gone since the listing: that is the goal.
                        continue;
                    }
                }
                None => dir
                    .remove_entry(name)
                    .map_err(|err| failure(format!("{here}: {}", err.message), &here))?,
            }
            w.removed.files += 1;
            w.removed.bytes = w.removed.bytes.saturating_add(len);
        }
        (w.after_each)(w.removed.files + w.removed.dirs);
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    struct Temp(PathBuf);

    impl Temp {
        fn new(label: &str) -> Temp {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "ckpt-ws-delete-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Temp(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn ignored_only_frees_the_ignored_roots_and_leaves_everything_else() {
        let temp = Temp::new("ignored-only");
        let root = temp.path().join("tree");
        for (rel, body) in [
            ("src/lib.rs", "pub fn a() {}\n"),
            ("notes.md", "notes\n"),
            ("target/debug/app", "binary"),
            ("target/debug/deps/x.rlib", "rlib"),
            ("crates/a/target/b.o", "object"),
            ("crates/a/src/lib.rs", "fn b() {}\n"),
            (".git/HEAD", "ref: refs/heads/main\n"),
            (".checkpoint-workspace", "{}"),
            ("build.log", "log"),
        ] {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        std::fs::create_dir_all(root.join("empty-project-dir")).unwrap();
        let full = Known {
            files: HashMap::from([(
                "src/lib.rs".to_string(),
                Witness::Content {
                    hash: "not consulted".to_string(),
                    size: 0,
                },
            )]),
            ignored: ["target", "crates/a/target", "build.log"]
                .into_iter()
                .map(str::to_string)
                .collect(),
            protected: [".git".to_string()].into_iter().collect(),
            unrestricted: false,
            only_ignored: false,
            selected: None,
        };
        let dir = PlatformRootedDir::open(&root).unwrap();
        let mut gate_asked = false;
        let removed = remove_known_gated(&dir, &full.ignored_only(), &mut |_| {}, &mut || {
            gate_asked = true;
            Ok(())
        })
        .unwrap();
        assert!(
            !gate_asked,
            "the repository is not touched, so its gate is not asked"
        );
        assert_eq!(removed.files, 4, "{removed:?}");
        assert_eq!(removed.bytes, 6 + 4 + 6 + 3);
        for gone in ["target", "crates/a/target", "build.log"] {
            assert!(!root.join(gone).exists(), "{gone} should be freed");
        }
        for kept in [
            "src/lib.rs",
            "notes.md",
            "crates/a/src/lib.rs",
            ".git/HEAD",
            ".checkpoint-workspace",
            "empty-project-dir",
            "crates/a",
        ] {
            assert!(root.join(kept).exists(), "{kept} must stay");
        }
    }

    /// Review: ignored-only never changes a project directory's mode (they
    /// are not in the rescue, H10). An ignored root it cannot reach without
    /// that stops the walk instead.
    #[test]
    fn ignored_only_never_changes_a_project_directorys_mode() {
        let temp = Temp::new("ignored-only-mode");
        let root = temp.path().join("tree");
        std::fs::create_dir_all(root.join("locked/target")).unwrap();
        std::fs::write(root.join("locked/target/x.o"), "o").unwrap();
        std::fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o500))
            .unwrap();
        let full = Known {
            ignored: ["locked/target".to_string()].into_iter().collect(),
            ..Known::default()
        };
        let dir = PlatformRootedDir::open(&root).unwrap();
        let result = remove_known(&dir, &full.ignored_only(), &mut |_| {});
        let mode = std::fs::metadata(root.join("locked"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        std::fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        assert_eq!(mode, 0o500, "the project directory's mode is untouched");
        // Its contents could go (`target/` itself is writable), but removing
        // `target/` from the read-only project directory needs a chmod the
        // walk will not make: it stops there instead.
        assert!(
            result.is_err(),
            "the walk stops rather than chmod: {result:?}"
        );
        assert!(root.join("locked/target").is_dir());
    }

    #[test]
    fn ignored_only_still_refuses_a_repository_that_appeared_inside_an_ignored_root() {
        let temp = Temp::new("ignored-only-repo");
        let root = temp.path().join("tree");
        std::fs::create_dir_all(root.join("target/vendored/.git")).unwrap();
        std::fs::write(root.join("target/vendored/.git/HEAD"), "x").unwrap();
        std::fs::write(root.join("keep.txt"), "x").unwrap();
        let full = Known {
            ignored: ["target".to_string()].into_iter().collect(),
            ..Known::default()
        };
        let dir = PlatformRootedDir::open(&root).unwrap();
        let err = remove_known(&dir, &full.ignored_only(), &mut |_| {}).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify", "{}", err.message);
        assert!(root.join("target/vendored/.git/HEAD").exists());
        assert!(root.join("keep.txt").exists());
    }

    #[test]
    fn it_empties_a_tree_counts_what_it_removed_and_leaves_the_root() {
        let temp = Temp::new("tree");
        let root = temp.path().join("tree");
        std::fs::create_dir_all(root.join("a/b/c")).unwrap();
        std::fs::write(root.join("a/b/c/deep.txt"), b"12345").unwrap();
        std::fs::write(root.join("a/top.txt"), b"123").unwrap();
        std::fs::write(root.join("root.txt"), b"1").unwrap();
        std::fs::create_dir(root.join("empty")).unwrap();
        let dir = PlatformRootedDir::open(&root).unwrap();
        let mut seen = Vec::new();
        let removed = remove_contents(&dir, &mut |n| seen.push(n)).unwrap();
        assert_eq!(removed.files, 3);
        assert_eq!(removed.dirs, 4);
        assert_eq!(removed.bytes, 9);
        assert_eq!(seen.first(), Some(&1));
        assert_eq!(seen.last(), Some(&7));
        assert!(root.is_dir());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    }

    #[test]
    fn a_directory_on_another_volume_is_never_entered_and_fails_the_delete() {
        // A real mount needs root, so the comparison is injected at the
        // authority level: the directory named `mnt` is reported as a
        // different volume. The descent, the refusal and the guarantee that
        // nothing inside is touched are the real code.
        use std::os::unix::fs::MetadataExt;
        let temp = Temp::new("mount");
        let root = temp.path().join("tree");
        std::fs::create_dir_all(root.join("a/mnt/deeper")).unwrap();
        std::fs::write(root.join("a/mnt/keep.txt"), b"not ours").unwrap();
        std::fs::write(root.join("a/mnt/deeper/keep2.txt"), b"not ours either").unwrap();
        std::fs::write(root.join("a/ours.txt"), b"ours").unwrap();
        let foreign = std::fs::metadata(root.join("a/mnt")).unwrap().ino();
        let dir = PlatformRootedDir::open(&root).unwrap();
        let err = remove_contents_with(&dir, &mut |_| {}, &|_, child| child.inode != foreign)
            .unwrap_err();
        assert_eq!(err.code, "ws/delete-failed");
        assert!(err.message.contains("a/mnt"), "{}", err.message);
        assert!(err.message.contains("mount point"), "{}", err.message);
        assert_eq!(
            std::fs::read(root.join("a/mnt/keep.txt")).unwrap(),
            b"not ours"
        );
        assert!(root.join("a/mnt/deeper/keep2.txt").exists());
        // The production comparison (device equality) finds nothing odd
        // here and deletes everything.
        remove_contents(&dir, &mut |_| {}).unwrap();
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    }

    #[test]
    fn a_symlink_is_removed_as_a_link_and_its_target_is_never_entered() {
        let temp = Temp::new("links");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("precious"), b"keep me").unwrap();
        let root = temp.path().join("tree");
        std::fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("to-dir")).unwrap();
        std::os::unix::fs::symlink(outside.join("precious"), root.join("to-file")).unwrap();
        std::os::unix::fs::symlink("nowhere", root.join("dangling")).unwrap();
        let dir = PlatformRootedDir::open(&root).unwrap();
        let removed = remove_contents(&dir, &mut |_| {}).unwrap();
        assert_eq!(removed.files, 3);
        assert_eq!(removed.bytes, 0, "a link weighs nothing");
        assert_eq!(std::fs::read(outside.join("precious")).unwrap(), b"keep me");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    }

    #[test]
    fn read_only_directories_are_made_writable_and_removed() {
        let temp = Temp::new("readonly");
        let root = temp.path().join("tree");
        std::fs::create_dir_all(root.join("mod/inner")).unwrap();
        std::fs::write(root.join("mod/inner/file"), b"x").unwrap();
        std::fs::write(root.join("mod/file"), b"y").unwrap();
        std::fs::set_permissions(
            root.join("mod/inner"),
            std::fs::Permissions::from_mode(0o555),
        )
        .unwrap();
        std::fs::set_permissions(root.join("mod"), std::fs::Permissions::from_mode(0o555)).unwrap();
        let dir = PlatformRootedDir::open(&root).unwrap();
        let removed = remove_contents(&dir, &mut |_| {}).unwrap();
        assert_eq!(removed.files, 2);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    }

    #[test]
    fn a_name_that_is_not_utf8_fails_loudly_and_removes_nothing_else_silently() {
        use std::os::unix::ffi::OsStrExt;
        let temp = Temp::new("nonutf8");
        let root = temp.path().join("tree");
        std::fs::create_dir_all(&root).unwrap();
        let odd = std::ffi::OsStr::from_bytes(b"bad-\xff-name");
        std::fs::write(root.join(odd), b"x").unwrap();
        let dir = PlatformRootedDir::open(&root).unwrap();
        let err = remove_contents(&dir, &mut |_| {}).unwrap_err();
        assert_eq!(err.code, "ws/delete-failed");
        assert!(root.join(odd).exists(), "it is still there, not skipped");
    }
}

/// The accounting: the delete removes only what the verified walk saw,
/// unchanged, and what is ignored or approved on purpose. Every case here
/// uses a real tree, a real walk and real files.
#[cfg(all(test, unix))]
mod known_tests {
    use super::*;
    use crate::classify::Policy;
    use crate::observe::observe_files;
    use checkpoint_capture::{Boundary, IgnoreSet};
    use std::path::{Path, PathBuf};

    struct Temp(PathBuf);

    impl Temp {
        fn new(label: &str) -> Temp {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "ckpt-ws-known-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Temp(path)
        }

        /// Write a file, then age its mtime by an hour, so a later rewrite
        /// differs from it whatever the filesystem's timestamp granularity
        /// (a coarse clock would otherwise let a rewrite in the same tick
        /// look untouched, and the test would flake).
        fn write(&self, rel: &str, body: &str) {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, body).unwrap();
            let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The walk a reclaim proves the tree with, over `.ckptignore` = `target/`.
    fn walk(root: &Path) -> Walked {
        let rooted = PlatformRootedDir::open(root).unwrap();
        let policy = Policy {
            ignore: IgnoreSet::from_text("target/\n"),
            boundary: Boundary::new(root),
        };
        observe_files(&rooted, &policy).unwrap()
    }

    /// The digest of every file under `root` (what the rescue manifest holds):
    /// the delete compares every file's content with these before it unlinks.
    fn digests_of(root: &Path) -> HashMap<String, String> {
        fn visit(root: &Path, here: &Path, out: &mut HashMap<String, String>) {
            for entry in std::fs::read_dir(here).unwrap() {
                let entry = entry.unwrap();
                let kind = entry.file_type().unwrap();
                if kind.is_dir() {
                    visit(root, &entry.path(), out);
                } else if kind.is_file() {
                    let rel = entry
                        .path()
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned();
                    let bytes = std::fs::read(entry.path()).unwrap();
                    out.insert(rel, checkpoint_format::sha256_hex(&bytes));
                }
            }
        }
        let mut out = HashMap::new();
        visit(root, root, &mut out);
        out
    }

    fn standard(label: &str) -> Temp {
        let t = Temp::new(label);
        t.write("src/lib.rs", "pub fn a() {}\n");
        t.write("docs/notes.md", "notes\n");
        t.write("target/debug/app", "binary");
        t.write(".git/HEAD", "ref: refs/heads/main\n");
        t.write(".checkpoint-workspace", "{}");
        t
    }

    fn run(temp: &Temp, known: &Known) -> Result<Removed, CheckpointError> {
        let dir = PlatformRootedDir::open(&temp.0).unwrap();
        remove_known(&dir, known, &mut |_| {})
    }

    /// A recycle's selective removal: only the chosen files go (each through
    /// the last look), the kept ones stay, an emptied directory that is not
    /// kept goes, ignored roots and `.git` are never entered; a file the walk
    /// did not see, or a kept one that changed, stops it and is kept.
    #[test]
    fn a_selection_removes_only_what_was_chosen_and_stops_on_anything_new() {
        let t = standard("selected");
        t.write("notes/HANDOFF.md", "handoff\n");
        t.write(".env", "SECRET=1\n");
        let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
        let remove: HashSet<String> = ["notes/HANDOFF.md", ".env", "docs/notes.md"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let keep_dirs: HashSet<String> = ["src", "docs"].into_iter().map(str::to_string).collect();
        let selected = known.selected(remove.clone(), keep_dirs.clone());
        let removed = run(&t, &selected).unwrap();
        assert_eq!(removed.files, 3);
        assert_eq!(
            left(&t),
            [
                ".checkpoint-workspace",
                ".git/HEAD",
                "src/lib.rs",
                "target/debug/app"
            ]
        );
        assert!(
            t.0.join("docs").is_dir(),
            "a kept directory stays though empty"
        );
        assert!(!t.0.join("notes").exists(), "an emptied one goes");

        // Something new after the walk: kept, and nothing else goes.
        let t = standard("selected-new");
        t.write(".env", "SECRET=1\n");
        let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
        t.write("src/zz-late.rs", "late\n");
        let selected = known.selected(
            [".env".to_string(), "src/lib.rs".to_string()]
                .into_iter()
                .collect(),
            keep_dirs.clone(),
        );
        let err = run(&t, &selected).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify");
        assert!(t.0.join("src/zz-late.rs").is_file());

        // A kept file that changed after the walk: stops, kept.
        let t = standard("selected-changed");
        let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
        std::fs::write(t.0.join("src/lib.rs"), "pub fn b() {}\n").unwrap();
        let selected = known.selected(
            ["docs/notes.md".to_string()].into_iter().collect(),
            keep_dirs,
        );
        let err = run(&t, &selected).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify");
        assert_eq!(
            std::fs::read_to_string(t.0.join("src/lib.rs")).unwrap(),
            "pub fn b() {}\n"
        );
    }

    fn left(temp: &Temp) -> Vec<String> {
        let mut out = Vec::new();
        fn walk_dir(root: &Path, here: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(here).unwrap() {
                let entry = entry.unwrap();
                let rel = entry
                    .path()
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                if entry.file_type().unwrap().is_dir() {
                    walk_dir(root, &entry.path(), out);
                } else {
                    out.push(rel);
                }
            }
        }
        walk_dir(&temp.0, &temp.0, &mut out);
        out.sort();
        out
    }

    #[test]
    fn exactly_what_was_verified_ignored_or_approved_is_removed() {
        let t = standard("exact");
        let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
        let removed = run(&t, &known).unwrap();
        assert!(left(&t).is_empty());
        // 2 data files + target/debug/app + .git/HEAD + the marker.
        assert_eq!(removed.files, 5);
    }

    #[test]
    fn a_file_created_after_the_walk_stops_the_delete_and_survives() {
        let t = standard("created");
        let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
        t.write("src/new.rs", "written late\n");
        let err = run(&t, &known).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify");
        assert!(err.message.contains("src/new.rs"), "{}", err.message);
        assert!(left(&t).contains(&"src/new.rs".to_string()));
        assert_eq!(
            std::fs::read_to_string(t.0.join("src/new.rs")).unwrap(),
            "written late\n"
        );
    }

    #[test]
    fn a_known_file_that_changed_stops_the_delete_whatever_its_size() {
        // Same size, so a size check alone would pass it: the stamp's
        // mtime/ctime/inode catch it.
        let t = standard("changed");
        let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
        std::fs::write(t.0.join("docs/notes.md"), "NOTES\n").unwrap();
        let err = run(&t, &known).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify");
        assert!(err.message.contains("docs/notes.md"), "{}", err.message);
        assert_eq!(
            std::fs::read_to_string(t.0.join("docs/notes.md")).unwrap(),
            "NOTES\n"
        );
    }

    #[test]
    fn a_known_file_replaced_by_another_with_the_same_content_stops_the_delete() {
        let t = standard("replaced");
        let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
        std::fs::remove_file(t.0.join("docs/notes.md")).unwrap();
        t.write("docs/notes.md", "notes\n");
        let err = run(&t, &known).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify");
        assert!(left(&t).contains(&"docs/notes.md".to_string()));
    }

    #[test]
    fn a_link_is_recognised_by_its_target() {
        let t = standard("link");
        std::os::unix::fs::symlink("src/lib.rs", t.0.join("alias")).unwrap();
        let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
        std::fs::remove_file(t.0.join("alias")).unwrap();
        std::os::unix::fs::symlink("elsewhere", t.0.join("alias")).unwrap();
        let err = run(&t, &known).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify");
        assert!(err.message.contains("alias"), "{}", err.message);
        assert!(std::fs::symlink_metadata(t.0.join("alias")).is_ok());
    }

    #[test]
    fn anything_beneath_an_ignored_root_goes_without_accounting() {
        let t = standard("ignored");
        let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
        t.write("target/late/obj.o", "late build output");
        std::fs::create_dir_all(t.0.join("target/empty-late")).unwrap();
        let removed = run(&t, &known).unwrap();
        assert!(left(&t).is_empty());
        assert!(removed.files >= 6);
    }

    #[test]
    fn a_new_empty_directory_carries_no_data_and_goes() {
        let t = standard("emptydir");
        let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
        std::fs::create_dir_all(t.0.join("src/fresh/deeper")).unwrap();
        run(&t, &known).unwrap();
        assert!(left(&t).is_empty());
        assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), 0);
    }

    #[test]
    fn metadata_that_arrives_beneath_an_ignored_root_stops_the_delete() {
        for name in [".git", ".jj", ".sl", ".checkpoint-workspace"] {
            let t = standard("late-meta");
            let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
            t.write(&format!("target/late/lib/{name}"), "x");
            let err = run(&t, &known).unwrap_err();
            assert_eq!(err.code, "ws/changed-after-verify", "{name}");
            assert!(
                err.message.contains(&format!("target/late/lib/{name}")),
                "{name}"
            );
            assert!(
                t.0.join(format!("target/late/lib/{name}")).exists(),
                "{name}"
            );
        }
        // A store beneath an ignored root, too.
        let t = standard("late-store");
        let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
        t.write("target/late/s/store.json", "{}");
        for sub in ["heads", "records", "objects"] {
            std::fs::create_dir_all(t.0.join("target/late/s").join(sub)).unwrap();
        }
        let err = run(&t, &known).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify");
        assert!(err.message.contains("target/late/s"), "{}", err.message);
    }

    #[test]
    fn only_the_approved_protected_metadata_is_removable() {
        // The root's own `.git` and the marker were approved by the plan.
        // A nested repository the walk meets now was not.
        let t = standard("protected");
        t.write("vendor/dep/.git/HEAD", "ref: refs/heads/main\n");
        t.write("vendor/dep/lib.c", "int x;\n");
        let known = Known::from_walk(&walk(&t.0), &digests_of(&t.0));
        let err = run(&t, &known).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify");
        assert!(left(&t).contains(&"vendor/dep/.git/HEAD".to_string()));
    }

    #[test]
    fn without_a_stat_identity_a_file_is_recognised_by_its_digest() {
        // Where the platform gives no stat tuple (Windows), the digest the
        // rescue manifest holds stands in for it, re-computed on the file.
        let t = standard("content");
        let mut walked = walk(&t.0);
        for entry in &mut walked.entries {
            entry.stamp = None;
        }
        let digest = |body: &str| checkpoint_format::sha256_hex(body.as_bytes());
        let hashes: HashMap<String, String> = [
            ("src/lib.rs".to_string(), digest("pub fn a() {}\n")),
            ("docs/notes.md".to_string(), digest("notes\n")),
        ]
        .into();
        let known = Known::from_walk(&walked, &hashes);
        // Unchanged: removed.
        run(&t, &known).unwrap();
        assert!(left(&t).is_empty());

        // Same size, different bytes: stopped.
        let t = standard("content-changed");
        let mut walked = walk(&t.0);
        for entry in &mut walked.entries {
            entry.stamp = None;
        }
        let known = Known::from_walk(&walked, &hashes);
        std::fs::write(t.0.join("docs/notes.md"), "NOTES\n").unwrap();
        let err = run(&t, &known).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify");
        assert!(left(&t).contains(&"docs/notes.md".to_string()));

        // No stamp and no digest: it can never be proven, so it is never removed.
        let t = standard("content-unknown");
        let mut walked = walk(&t.0);
        for entry in &mut walked.entries {
            entry.stamp = None;
        }
        let known = Known::from_walk(&walked, &HashMap::new());
        let err = run(&t, &known).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify");
        assert!(
            left(&t).contains(&"src/lib.rs".to_string())
                || left(&t).contains(&"docs/notes.md".to_string())
        );
    }
}

/// Hard links, the change time, and the content check that decides (H75).
#[cfg(all(test, unix))]
mod witness_tests {
    use super::*;
    use crate::classify::Policy;
    use crate::observe::observe_files;
    use checkpoint_capture::{Boundary, IgnoreSet};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    struct Temp(PathBuf);

    impl Temp {
        fn new(label: &str) -> Temp {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "ckpt-ws-witness-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Temp(path)
        }

        /// `age`: how long ago the mtime is set (None: leave it fresh).
        fn write(&self, rel: &str, body: &str, age: Option<u64>) {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, body).unwrap();
            if let Some(secs) = age {
                set_mtime(&path, SystemTime::now() - Duration::from_secs(secs));
            }
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn set_mtime(path: &Path, when: SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    fn walk(root: &Path) -> Walked {
        let rooted = PlatformRootedDir::open(root).unwrap();
        let policy = Policy {
            ignore: IgnoreSet::none(),
            boundary: Boundary::new(root),
        };
        observe_files(&rooted, &policy).unwrap()
    }

    fn digests(files: &[(&str, &str)]) -> HashMap<String, String> {
        files
            .iter()
            .map(|(p, body)| {
                (
                    p.to_string(),
                    checkpoint_format::sha256_hex(body.as_bytes()),
                )
            })
            .collect()
    }

    fn run(temp: &Temp, known: &Known) -> Result<Removed, CheckpointError> {
        let dir = PlatformRootedDir::open(&temp.0).unwrap();
        remove_known(&dir, known, &mut |_| {})
    }

    #[test]
    fn every_name_of_a_hard_linked_file_is_removed_though_each_unlink_moves_the_others_ctime() {
        let t = Temp::new("hardlink");
        t.write("a.txt", "shared\n", Some(3600));
        for n in 0..4 {
            std::fs::hard_link(t.0.join("a.txt"), t.0.join(format!("l{n}.txt"))).unwrap();
        }
        let hashes = digests(&[("a.txt", "shared\n")]);
        let mut all = hashes.clone();
        for n in 0..4 {
            all.insert(format!("l{n}.txt"), hashes["a.txt"].clone());
        }
        let known = Known::from_walk(&walk(&t.0), &all);
        let removed = run(&t, &known).unwrap();
        assert_eq!(removed.files, 5);
        assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), 0);
    }

    #[test]
    fn without_a_digest_a_hard_link_sibling_cannot_be_proven_and_stops_the_delete() {
        let t = Temp::new("hardlink-nohash");
        t.write("a.txt", "shared\n", Some(3600));
        std::fs::hard_link(t.0.join("a.txt"), t.0.join("b.txt")).unwrap();
        let known = Known::from_walk(&walk(&t.0), &HashMap::new());
        let err = run(&t, &known).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify");
        // Nothing was removed blind: every file needs its digest.
        assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), 2);
    }

    #[test]
    fn a_same_size_write_that_keeps_the_mtime_is_caught_by_re_reading_the_content() {
        // Only the change time moves, which a hard link's sibling going
        // moves too. The digest settles it.
        let t = Temp::new("same-tick");
        t.write("notes.md", "notes\n", Some(3600));
        let mtime = std::fs::metadata(t.0.join("notes.md"))
            .unwrap()
            .modified()
            .unwrap();
        let known = Known::from_walk(&walk(&t.0), &digests(&[("notes.md", "notes\n")]));
        std::fs::write(t.0.join("notes.md"), "NOTES\n").unwrap();
        set_mtime(&t.0.join("notes.md"), mtime);
        let err = run(&t, &known).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify");
        assert_eq!(
            std::fs::read_to_string(t.0.join("notes.md")).unwrap(),
            "NOTES\n"
        );
    }

    #[test]
    fn a_just_written_file_is_compared_with_its_digest_and_goes_when_it_matches() {
        let t = Temp::new("fresh");
        t.write("fresh.txt", "fresh\n", None);
        let known = Known::from_walk(&walk(&t.0), &digests(&[("fresh.txt", "fresh\n")]));
        // Unchanged: the content agrees and the file goes.
        run(&t, &known).unwrap();
        assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), 0);

        // No digest to compare with: never removed blind.
        let t = Temp::new("fresh-nohash");
        t.write("fresh.txt", "fresh\n", None);
        let known = Known::from_walk(&walk(&t.0), &HashMap::new());
        let err = run(&t, &known).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify");
        assert!(t.0.join("fresh.txt").exists());
    }

    /// The walk as the verifying one saw it, made to have begun long after
    /// every time in it: under the old rule (hash only inside the racy margin
    /// of the walk) each file here would have been accepted on its stamp.
    fn walked_long_after(root: &Path) -> Walked {
        let mut walked = walk(root);
        let newest = walked
            .entries
            .iter()
            .filter_map(|e| e.stamp.map(|s| s.newest_ns()))
            .max()
            .unwrap();
        walked.started_at_ns = newest + 3_600_000_000_000;
        walked
    }

    /// H75: a stamp that has not moved since the verifying walk is no proof
    /// that the bytes have not (a store through a shared mapping into a page
    /// that is already dirty moves neither time). Here the stamp is EXACTLY
    /// the one the walk recorded, and old; the rescue holds other bytes. The
    /// content, read on the handle before the unlink, stops the delete, and
    /// the file is put back as it is.
    #[test]
    fn an_unmoved_stamp_is_not_proof_the_bytes_are_the_rescued_ones() {
        let t = Temp::new("unmoved");
        t.write("db.bin", "SECOND", Some(3600));
        let known = Known::from_walk(&walked_long_after(&t.0), &digests(&[("db.bin", "FIRST!")]));
        let err = run(&t, &known).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify");
        assert!(err.message.contains("db.bin"), "{}", err.message);
        assert_eq!(
            std::fs::read_to_string(t.0.join("db.bin")).unwrap(),
            "SECOND"
        );
        // Nothing is left at a private name: the entry went back.
        assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), 1);
    }

    /// However old its stamp, a file the rescue manifest has no digest for is
    /// never removed on the stamp alone; with its digest it goes.
    #[test]
    fn an_old_file_without_a_digest_is_never_removed_on_its_stamp_alone() {
        let t = Temp::new("old");
        t.write("old.txt", "old\n", Some(3600));
        let walked = walked_long_after(&t.0);
        let err = run(&t, &Known::from_walk(&walked, &HashMap::new())).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify");
        assert!(t.0.join("old.txt").exists());
        let known = Known::from_walk(&walked, &digests(&[("old.txt", "old\n")]));
        run(&t, &known).unwrap();
        assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), 0);
    }
}
