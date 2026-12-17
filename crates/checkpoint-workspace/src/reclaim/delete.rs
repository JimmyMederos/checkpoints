//! Deleting a tree through its open directory handle, and only what is known.
//!
//! Never `rm -rf` by path string. The tree to delete is held as a
//! [`PlatformRootedDir`] (its identity witnessed when it was opened), and
//! every removal is a single-component, handle-relative, no-follow call
//! through the `checkpoint-fs` authority's workspace removal
//! (`open_workspace_child`, `remove_workspace_child*`): each subdirectory is
//! entered no-follow on its name, identity pinned, and the kernel itself
//! refusing to cross into a mount (a same-filesystem bind mount, a Windows
//! bind link included), and its entries are unlinked by name, so a directory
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
//! # Workspace removal on Windows (DESIGN B6)
//!
//! Every removal here is a workspace removal: read-only files and folders go
//! (`IGNORE_READONLY`, POSIX semantics only, no legacy fallback); a regular
//! file is held denying writers while it is marked, so a program writing it,
//! or mapping it for writing, keeps it (`ws/delete-failed`); a reparse point
//! that is not a link, a case-sensitive folder, and a tree on another volume
//! kind or in a cloud sync root are refused with their own `fs/` codes. In
//! the regions nothing is rescued from (ignored roots, disposable contents)
//! entries are removed by the name the listing gave (`CON`, `trail.`); project
//! data keeps the checked names a rescue holds. Entries that carried named
//! data streams are counted (`Removed::with_streams`).
//!
//! Directories the owner made read-only (Go's module cache is the common
//! case) cannot have their entries removed; the owner bits are restored
//! through the parent's no-follow chmod first. Names that are not UTF-8
//! cannot be spelled to the authority and fail the delete loudly: the tree
//! stays in the trash area, the record says so, and nothing is silently
//! skipped.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};

use checkpoint_capture::{ignore::is_ignored, StatStamp, WalkEntryKind};
use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{
    ChildName, EntryKind, EntryMeta, Existing, HandleIdentity, PlatformRootedDir, Unlinked,
};

use super::tree_checks::patiently;
use crate::observe::{is_aside_name, Walked};

/// What the delete may remove.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Removed {
    pub files: u64,
    pub dirs: u64,
    /// Bytes of regular files unlinked.
    pub bytes: u64,
    /// Entries removed that carried named data streams other than
    /// `Zone.Identifier` (Windows alternate data streams): no save holds
    /// them, so they went with their entry unrescued (HAZARDS W7). Zero
    /// elsewhere.
    pub with_streams: u64,
}

impl Removed {
    fn count_streams(&mut self, unlinked: Unlinked) {
        if unlinked.named_streams > 0 {
            self.with_streams += 1;
        }
    }

    /// Remove the emptied tree itself, `name` in `parent`, as its contents
    /// went (read-only or not), and count its own named streams with theirs.
    pub fn remove_root(
        &mut self,
        parent: &PlatformRootedDir,
        name: &str,
    ) -> Result<(), CheckpointError> {
        let unlinked =
            patiently(|| parent.remove_empty_workspace_child_dir(ChildName::Checked(name)))?;
        self.count_streams(unlinked);
        Ok(())
    }
}

/// What a removal refuses for what the entry or its volume is (Windows).
pub(super) const REFUSED_AS_IT_IS: [&str; 5] = [
    "fs/case-sensitive-directory",
    "fs/reparse-point-refused",
    "fs/delete-semantics-unavailable",
    "fs/unsupported-volume",
    "fs/cloud-sync-root",
];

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
#[derive(Debug, Clone)]
struct Selection {
    /// Project-data paths to remove, each through the last look.
    remove: HashSet<String>,
    /// Directories that stay even when they are left empty.
    keep_dirs: HashSet<String>,
    /// What these rules ignore is build output, wherever it came from (W60).
    output: checkpoint_capture::IgnoreSet,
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
    /// What `ignore` matches is carried as build output, as the proof would
    /// have carried it had it been there then (not a name of Git's or ckpt's:
    /// the walk takes that for metadata first).
    pub fn selected(
        &self,
        remove: HashSet<String>,
        keep_dirs: HashSet<String>,
        output: &checkpoint_capture::IgnoreSet,
    ) -> Known {
        Known {
            files: self.files.clone(),
            ignored: self.ignored.clone(),
            protected: self.protected.clone(),
            unrestricted: false,
            only_ignored: false,
            selected: Some(Selection {
                remove,
                keep_dirs,
                output: output.clone(),
            }),
        }
    }

    /// The folder `rel`, in one that a removal by this accounting entered:
    /// `None`, it is carried as it is; `Some(true)`, it is entered and removed
    /// once it is empty; `Some(false)`, entered and kept. The one rule for what
    /// a recycle removes and what it asks about first (W60).
    pub(crate) fn folder(&self, rel: &str) -> Option<bool> {
        let kept = |s: &Selection| s.keep_dirs.contains(rel);
        let data = self.region(rel, Region::Data) == Region::Data;
        data.then(|| !self.selected.as_ref().is_some_and(kept))
    }

    /// Is `rel` the top of something removed without rescue by the name its
    /// folder lists (an ignored root)?
    pub(super) fn ignores(&self, rel: &str) -> bool {
        self.ignored.contains(rel)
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
        } else if self.selected.as_ref().is_some_and(|s| {
            let name = rel.rsplit('/').next().unwrap_or(rel);
            !crate::observe::is_metadata_name(name) && is_ignored(rel, &s.output)
        }) {
            Region::Ignored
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

/// A refusal the workspace removal itself made (`fs/case-sensitive-directory`,
/// `fs/reparse-point-refused`, `fs/delete-semantics-unavailable`,
/// `fs/unsupported-volume`, `fs/cloud-sync-root`): kept as it is, with the
/// tree path; anything else is `ws/delete-failed`.
fn refused(err: CheckpointError, here: &str) -> CheckpointError {
    if REFUSED_AS_IT_IS.contains(&err.code) {
        let mut err = err;
        let path = here.trim_start_matches('/');
        err.detail.set(
            "path",
            JsonValue::from(if path.is_empty() { "." } else { path }),
        );
        return err;
    }
    failure(format!("{here}: {}", err.message), here)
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
    let mut removed = Removed::default();
    remove_known_gated(dir, known, after_each, &mut || Ok(()), &mut removed)?;
    Ok(removed)
}

/// [`remove_known`] that removes the root `.git` LAST and asks `before_git`
/// first. Everything else in the tree is deleted before the repository is
/// touched; then `before_git` takes one more look at the history (a commit or
/// a stash made while the rest was being deleted lives in `.git`, which is
/// still whole), and an error from it stops the delete with `.git` standing.
/// The one window left is the deletion of `.git` itself. What was removed is
/// added to `removed`, also when the delete stops.
pub fn remove_known_gated(
    dir: &PlatformRootedDir,
    known: &Known,
    after_each: &mut dyn FnMut(u64),
    before_git: &mut dyn FnMut() -> Result<(), CheckpointError>,
    removed: &mut Removed,
) -> Result<(), CheckpointError> {
    remove_with(
        dir,
        known,
        after_each,
        &|parent, child| parent.device == child.device,
        before_git,
        removed,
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
    removed: &mut Removed,
) -> Result<(), CheckpointError> {
    // The top of a workspace tree (Windows: a local NTFS volume, not in a
    // cloud sync root, not case-sensitive, not a reparse point other than a
    // link). Disposable contents (`remove_contents`: a staging container, a
    // worktree's administrative directory) are not a workspace tree, so the
    // volume and the sync root are not asked about; the rest is, here and
    // of every directory inside as it is opened.
    if known.unrestricted {
        dir.check_workspace_dir()
    } else {
        dir.check_workspace_root()
    }
    .map_err(|err| refused(err, ""))?;
    let mut walk = Walk {
        removed,
        after_each,
        same_volume,
        before_git,
    };
    remove_into(dir, "", Region::Data, known, &mut walk)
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
    removed: &'a mut Removed,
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
    let mut removed = Removed::default();
    remove_with(
        dir,
        &Known::unrestricted(),
        after_each,
        same_volume,
        &mut || Ok(()),
        &mut removed,
    )?;
    Ok(removed)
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

/// Does `dir` look like a Checkpoints store (`store.json`, `heads/`, `records/`,
/// `objects/`) or a bare Git repository (`HEAD`, `objects/`, `refs/`)?
///
/// When a filesystem reports `EntryKind::Unknown` (`DT_UNKNOWN`), sentinel
/// entries are resolved through the held `dir` handle (no-follow) only when
/// every sentinel name of one of the two shapes is present, keeping ordinary
/// ignored directories at zero extra syscalls. If a sentinel's metadata cannot
/// be read, fail closed ("might be a store") so reclaim refuses rather than
/// deletes.
fn looks_like_store_or_bare_repo(
    dir: &PlatformRootedDir,
    entries: &[checkpoint_fs::DirEntryInfo],
) -> bool {
    let mut has_store_json = false;
    let mut has_heads = false;
    let mut has_records = false;
    let mut has_objects = false;
    let mut has_head = false;
    let mut has_refs = false;
    for entry in entries {
        match entry.name.to_str() {
            Some("store.json") => has_store_json = true,
            Some("heads") => has_heads = true,
            Some("records") => has_records = true,
            Some("objects") => has_objects = true,
            Some("HEAD") => has_head = true,
            Some("refs") => has_refs = true,
            _ => {}
        }
    }
    let may_be_store = has_store_json && has_heads && has_records && has_objects;
    let may_be_bare = has_head && has_objects && has_refs;
    if !may_be_store && !may_be_bare {
        return false;
    }

    let is_sentinel = |name: &str| {
        (may_be_store && matches!(name, "store.json" | "heads" | "records" | "objects"))
            || (may_be_bare && matches!(name, "HEAD" | "objects" | "refs"))
    };

    let mut resolved: Vec<(&str, bool)> = Vec::new();
    for entry in entries {
        let Some(name) = entry.name.to_str() else {
            continue;
        };
        if !is_sentinel(name) {
            continue;
        }
        let is_dir = match entry.kind {
            EntryKind::Dir => true,
            EntryKind::Unknown => match dir.metadata(name) {
                Ok(Some(meta)) => meta.kind == EntryKind::Dir,
                // Gone since the listing: no longer part of a store or repo.
                Ok(None) => continue,
                // Cannot confirm what this sentinel is: fail closed so reclaim
                // refuses rather than deletes what might be a store or bare repo.
                Err(_) => return true,
            },
            _ => false,
        };
        resolved.push((name, is_dir));
    }
    crate::observe::looks_like_store(resolved.iter().copied())
        || crate::observe::looks_like_bare_repo(resolved.iter().copied())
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
    if inherited == Region::Ignored
        && !known.unrestricted
        && looks_like_store_or_bare_repo(dir, &entries)
    {
        return Err(changed(
            shown.trim_start_matches('/'),
            "is, or could not be confirmed not to be, a Checkpoints store or a bare \
             repository inside an ignored directory, and appeared after the plan found none",
        ));
    }
    for entry in entries {
        // Where nothing is rescued the name is only shown: what is removed is
        // what the listing gave ([`ChildName::Listed`]), in any bytes.
        let spelled = entry.name.to_string_lossy();
        if entry.name.to_str().is_none() && !known.unrestricted {
            return Err(failure(
                format!(
                    "{shown}/{} is not a UTF-8 name and cannot be removed by the rooted \
                     authority",
                    entry.name.to_string_lossy()
                ),
                shown,
            ));
        }
        let name: &str = &spelled;
        let here = format!("{shown}/{name}");
        let rel = here.trim_start_matches('/');
        // What nothing is rescued from is removed by the name the listing
        // gave (DESIGN B6f: `CON` or `trail.` under an ignored `node_modules`
        // goes); project data and approved metadata keep the checked name
        // every rescue holds, and such a name there refuses.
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
        let child = if region == Region::Ignored || known.unrestricted {
            ChildName::Listed(&entry.name)
        } else {
            ChildName::Checked(name)
        };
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
            EntryKind::Unknown => match dir.workspace_child_metadata(child)? {
                Some(meta) => meta.kind,
                // Gone since the listing: that is the goal.
                None => continue,
            },
            other => other,
        };
        if kind == EntryKind::Dir {
            let opened = match dir.open_workspace_child(child) {
                Ok(opened) => opened,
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
                // Windows: case-sensitive, or a reparse point that is not a
                // link (a cloud placeholder folder). Nothing in it was touched.
                Err(first)
                    if matches!(
                        first.code,
                        "fs/case-sensitive-directory" | "fs/reparse-point-refused"
                    ) =>
                {
                    return Err(refused(first, &here));
                }
                Err(first) => {
                    // A directory without owner rwx cannot be opened or
                    // emptied: restore the owner bits through the parent's
                    // no-follow chmod, then try once more.
                    let Some(meta) = dir.workspace_child_metadata(child)? else {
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
                            dir.chmod_workspace_child_dir(child, mode | 0o700)?;
                            dir.open_workspace_child(child).map_err(|_| first)?
                        }
                        None => return Err(first),
                    }
                }
            };
            if !(w.same_volume)(dir.identity(), opened.identity()) {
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
            if let Some(mode) = dir
                .workspace_child_metadata(child)?
                .and_then(|meta| meta.mode)
            {
                if mode & 0o700 != 0o700 && !keeps_mode {
                    dir.chmod_workspace_child_dir(child, mode | 0o700)?;
                }
            }
            remove_into(&opened, &here, region, known, w)?;
            drop(opened);
            // Selective: an emptied directory the result does not need goes
            // (`rmdir` refuses one that still holds anything: kept).
            if known.selected.is_some() {
                if known.folder(rel) == Some(true) {
                    if let Ok(unlinked) = dir.remove_empty_workspace_child_dir(child) {
                        w.removed.dirs += 1;
                        w.removed.count_streams(unlinked);
                    }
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
            match patiently(|| dir.remove_empty_workspace_child_dir(child)) {
                Ok(unlinked) => {
                    w.removed.dirs += 1;
                    w.removed.count_streams(unlinked);
                }
                // Gone already (another run finishing the same reclaim).
                Err(_) if dir.workspace_child_metadata(child)?.is_none() => {}
                Err(err) => return Err(refused(err, &here)),
            }
        } else {
            let meta = match dir.workspace_child_metadata(child)? {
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
            let unlinked = match data_witness {
                // Project data goes only through the last look at its
                // content, on the entry the unlink removes (H75).
                Some(witness) => {
                    let seen = Cell::new(false);
                    let unlinked = patiently(|| {
                        dir.remove_workspace_child_guarded(name, &|existing| {
                            held_is_rescued(rel, existing, witness, &seen)
                        })
                    })
                    .map_err(|err| {
                        if err.code == "ws/changed-after-verify" {
                            err
                        } else {
                            refused(err, &here)
                        }
                    })?;
                    if !seen.get() {
                        // Gone since the listing: that is the goal.
                        continue;
                    }
                    unlinked
                }
                None => patiently(|| dir.remove_workspace_child(child))
                    .map_err(|err| refused(err, &here))?,
            };
            w.removed.count_streams(unlinked);
            w.removed.files += 1;
            w.removed.bytes = w.removed.bytes.saturating_add(len);
        }
        (w.after_each)(w.removed.files + w.removed.dirs);
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests;
#[cfg(all(test, windows))]
mod windows_tests;

/// The accounting: the delete removes only what the verified walk saw,
/// unchanged, and what is ignored or approved on purpose. Every case here
/// uses a real tree, a real walk and real files.
#[cfg(all(test, unix))]
mod known_tests;

/// Hard links, the change time, and the content check that decides (H75).
#[cfg(all(test, unix))]
mod witness_tests;
