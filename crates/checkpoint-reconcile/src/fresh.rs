//! Writing a checkpoint out into a NEW directory, as fast as the disk allows.
//!
//! [`materialize_new_tree`] is the primitive `ckpt materialize` (and the
//! agent workspaces built on it) stand on. Its target must not exist; its
//! parent must. The whole tree is built in a private staging container
//! beside the target (`<parent>/.ckpt-materialize-<pid>-<random>/tree`,
//! mode 0700) and placed with ONE no-replace rename between the two held
//! directory handles. Whatever appeared at the target meanwhile wins: the
//! rename fails, nothing is replaced, the staging is removed.
//!
//! # Why a fresh tree is cheap and still contained
//!
//! The scratch materializer ([`crate::scratch_materialize_parallel`]) runs
//! every file through the general publication path: a walk from the root
//! for every file, a randomly named staging file and a rename onto the final
//! name, because a live tree may hold anything at that name. A directory
//! this run created a moment ago holds nothing, so [`checkpoint_fs::FreshTree`]
//! does none of that: each directory is created once (depth first, holding
//! only the handles on the current path); entries are written a directory at
//! a time through one reopened, identity-checked handle, so descriptors stay
//! bounded by the writer count whatever the number of directories;
//! each file is created at its final name with `O_CREAT|O_EXCL|O_NOFOLLOW`
//! and its mode in its parent's held handle; each link with `symlinkat`.
//! An entry that took a name first is an error, never overwritten or
//! followed. About five system calls per file instead of fifty.
//!
//! The paths themselves are judged exactly as every restore judges them:
//! the plan comes from [`plan_reconcile`] against an empty observation, with
//! the destination's name rules ([`ReconcilePolicy::for_destination`], asked
//! of the staging tree's own filesystem): Windows-unwritable names, 8.3
//! aliases and case collisions refuse the whole materialization before
//! anything is written (HAZARDS W23/W24), and a manifest path inside a
//! protected boundary (`.git`, the store, a floor) is planned as inert and
//! never written ([`FreshReport::inert`]). Every path is validated again
//! (C5) before its syscall.
//!
//! # Integrity
//!
//! Every blob is hashed against its content address exactly once before a
//! byte of it is written, by code this workspace owns: [`VerifiedBlobs`] is
//! implemented for the store's own [`checkpoint_cas::BlobReader`], whose
//! every read re-hashes the copy it serves (packed or loose) and never
//! serves one that does not match (`cas/corrupt-object`); any other
//! [`BlobSource`] goes through [`Rehashing`], which re-hashes what the port
//! returns (the engine's unconditional law, review F2). Hashing a second
//! time here would double the CPU cost of the whole materialization for
//! nothing. Every read is also capped at [`FreshOptions::max_blob_bytes`].
//! A damaged or missing object fails the materialization, the staging is
//! removed, and no target appears. Blob bytes held in memory at
//! once are bounded by [`FreshOptions::bytes_in_flight`] (a blob larger than
//! the whole budget runs alone).
//!
//! # Durability
//!
//! [`Durability::Durable`] (the default) makes the staged tree durable with
//! one barrier before it is placed (`syncfs` on the staging tree's held
//! descriptor on Linux; elsewhere each file is synced before it is closed
//! and every directory after), then syncs the parent after the rename, so a
//! reported tree survives a power loss.
//!
//! [`Durability::Recreatable`] skips both. It is for callers that can make
//! the tree again from the store, which holds every byte of it: a crash or
//! power loss can then lose or tear files of a tree that was reported
//! placed, and the caller must treat the tree as a cache it can rebuild
//! (an agent workspace about to be written over anyway). Nothing else
//! changes: content is verified, the target is never replaced, and a crash
//! before the rename leaves only the staging container, which nobody reads
//! and which can be removed.
//!
//! # Crashes
//!
//! Before the rename a crash leaves `<parent>/.ckpt-materialize-*`, and
//! the target untouched; after it, the whole tree at the target and, until
//! it is removed, an empty container. The seams `fresh-tree:mid-write`,
//! `fresh-tree:written-unplaced` and `fresh-tree:placed-staging-left`
//! (`checkpoint_format::seam::FRESH_TREE_CRASH_POINTS`) pin each.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};

use checkpoint_format::seam::crash_point;
use checkpoint_format::{error, CheckpointError, ContentHash, JsonObject, JsonValue};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::{FreshDir, FreshTree, NameSemantics, RootedDir};

use crate::engine::{default_write_threads, seams_armed, BlobSource, DEFAULT_MAX_BLOB_BYTES};
use crate::manifest::{TreeManifest, TreeObservation};
use crate::plan::{plan_reconcile, Boundary, Conflict, Effect, ReconcilePlan};
use crate::policy::ReconcilePolicy;
use crate::MODE_OBSERVABLE;

/// Every staging container starts with this name. A container left by a
/// crash holds nothing anyone relies on: remove it.
pub const STAGING_PREFIX: &str = ".ckpt-materialize-";

/// Name of the tree inside its staging container.
const TREE: &str = "tree";

#[cfg(test)]
static FAIL_PARENT_SYNC: AtomicBool = AtomicBool::new(false);

/// Default bound on blob bytes held in memory at once.
pub const DEFAULT_BYTES_IN_FLIGHT: u64 = 256 * 1024 * 1024;

/// Entries of one directory written under one open of it, at most: a large
/// directory is split so several writers can share it, and each open costs
/// a reopen from the tree's root and an identity check.
const UNIT: usize = 64;

/// Blob bytes that were hashed against their address before they were
/// returned. Implemented for the store's reader (which re-hashes every copy
/// it serves) and for [`Rehashing`] over any other [`BlobSource`]; nothing
/// else should implement it.
pub trait VerifiedBlobs {
    /// The bytes at `hash`, verified, or the read's refusal
    /// (`cas/corrupt-object`, `cas/missing-object`, ...). `limit` caps what
    /// is read where the source can refuse before reading.
    fn read_verified(&self, hash: &ContentHash, limit: u64) -> Result<Vec<u8>, CheckpointError>;

    /// The object's size, when the source knows it without reading it (a
    /// pack index). Lets the memory budget and the size check act before
    /// the bytes are read.
    fn size_hint(&self, hash: &ContentHash) -> Option<u64> {
        let _ = hash;
        None
    }
}

impl VerifiedBlobs for checkpoint_cas::BlobReader {
    fn read_verified(&self, hash: &ContentHash, _limit: u64) -> Result<Vec<u8>, CheckpointError> {
        // `read_bytes` re-hashes the stored bytes of whichever copy it
        // serves and refuses `cas/corrupt-object` when none matches; it
        // caps every read at `checkpoint_cas::MAX_READ_BYTES` (the default
        // `max_blob_bytes`; a smaller cap is checked after).
        self.read_bytes(hash)
    }

    fn size_hint(&self, hash: &ContentHash) -> Option<u64> {
        // The pack index answers with no system call; a loose object is
        // one `lstat` (and only objects of 1 MiB and more are loose).
        self.size(hash).ok()
    }
}

/// Any [`BlobSource`], with every blob re-hashed here before it is served.
pub struct Rehashing<S>(pub S);

impl<S: BlobSource> VerifiedBlobs for Rehashing<S> {
    fn read_verified(&self, hash: &ContentHash, _limit: u64) -> Result<Vec<u8>, CheckpointError> {
        let bytes = self.0.read_blob(hash)?;
        let actual = checkpoint_format::sha256_hex(&bytes);
        if actual != hash.as_str() {
            return Err(error::integrity_error(
                "cas/corrupt-object",
                "object bytes do not hash to their content address",
                JsonObject::from([
                    ("hash", JsonValue::Str(hash.as_str().to_string())),
                    ("actual", JsonValue::Str(actual)),
                    ("quarantined", JsonValue::Null),
                ]),
            ));
        }
        Ok(bytes)
    }
}

/// Whether the placed tree must survive a power loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// One barrier before the rename and a parent sync after it.
    Durable,
    /// No barrier: for a tree the caller can make again from the store
    /// (module docs).
    Recreatable,
}

/// Knobs of a fresh materialization.
#[derive(Debug, Clone, Copy)]
pub struct FreshOptions {
    pub durability: Durability,
    /// Writer threads (at least 1).
    pub threads: usize,
    pub max_blob_bytes: u64,
    /// Whether to give files the manifest's modes (`MODE_OBSERVABLE`).
    pub mode_observable: bool,
    /// Blob bytes read but not yet written, at most (one larger blob runs
    /// alone).
    pub bytes_in_flight: u64,
    /// Give every file this modification time (instead of the time it was
    /// written). `ws new` pins the last instant of the second before the
    /// write began, so the git index written after it is never "racily
    /// clean" (HAZARDS H147).
    pub mtime: Option<std::time::SystemTime>,
}

impl Default for FreshOptions {
    fn default() -> Self {
        FreshOptions {
            durability: Durability::Durable,
            threads: default_write_threads(),
            max_blob_bytes: DEFAULT_MAX_BLOB_BYTES,
            mode_observable: MODE_OBSERVABLE,
            bytes_in_flight: DEFAULT_BYTES_IN_FLIGHT,
            mtime: None,
        }
    }
}

/// What a fresh materialization wrote.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FreshReport {
    pub files: u64,
    pub links: u64,
    /// Directories created below the tree's root.
    pub directories: u64,
    /// Content bytes written.
    pub bytes: u64,
    /// Manifest paths a protected boundary kept out (planned inert, never
    /// written), with the boundary.
    pub inert: Vec<(String, Boundary)>,
    /// Whether the durability barrier ran (always `false` for
    /// [`Durability::Recreatable`]).
    pub synced: bool,
    /// The staging container left beside the target because it could not be
    /// removed after the rename (empty; remove it), if any.
    pub staging_left: Option<String>,
}

/// The plan for writing `manifest` into an empty directory whose filesystem
/// has the name rules `names`. Only creations can come out of it; anything
/// else is refused (`materialize/unexpected-effect`), never executed.
pub fn fresh_plan(
    manifest: &TreeManifest,
    names: NameSemantics,
) -> Result<ReconcilePlan, CheckpointError> {
    let policy = ReconcilePolicy {
        // A new directory has no root identity to match: writing elsewhere
        // is what this is for.
        accept_different_root: true,
        root_override_captured_for: manifest.root_id().map(str::to_string),
        ..ReconcilePolicy::default()
    }
    .for_destination(names);
    let plan = plan_reconcile(manifest, &TreeObservation::empty(), &policy)?;
    if let Some(other) = plan
        .effects
        .iter()
        .find(|e| !matches!(e, Effect::CreateFile { .. } | Effect::CreateLink { .. }))
    {
        return Err(error::refusal(
            "materialize/unexpected-effect",
            format!(
                "the plan for a new directory holds something other than a creation at {:?}; \
                 nothing was written",
                other.path()
            ),
            JsonObject::from([("path", JsonValue::from(other.path()))]),
        ));
    }
    // A path below another entry (a file or link `a` and a file `a/x`)
    // cannot both be written: refused before anything is created, never
    // discovered half way by an EEXIST.
    let written: std::collections::HashSet<&str> = plan.effects.iter().map(Effect::path).collect();
    for effect in &plan.effects {
        let mut path = effect.path();
        while let Some((parent, _)) = path.rsplit_once('/') {
            if written.contains(parent) {
                return Err(error::refusal(
                    "materialize/path-under-entry",
                    format!(
                        "the checkpoint holds {:?} and also {parent:?} as a file or link, so \
                         {parent:?} would have to be a directory and not be one; nothing was \
                         written",
                        effect.path()
                    ),
                    JsonObject::from([
                        ("path", JsonValue::from(effect.path())),
                        ("entry", JsonValue::from(parent)),
                    ]),
                ));
            }
            path = parent;
        }
    }
    Ok(plan)
}

/// Write every creation of `plan` (from [`fresh_plan`]) into `tree`.
///
/// Directories first, in path order (a parent before its children), then
/// files and links on up to `options.threads` workers. Stops at the first
/// failure and returns it (the lowest-positioned failure seen, with its path
/// in `detail.path`); what was written stays for [`FreshTree::discard`].
/// `sync_each` syncs each file before it is closed, for a platform without
/// a filesystem barrier.
pub fn write_fresh_tree<D, S>(
    tree: &mut FreshTree<D>,
    plan: &ReconcilePlan,
    blobs: &S,
    options: &FreshOptions,
    sync_each: bool,
) -> Result<FreshReport, CheckpointError>
where
    D: DirHandle + Sync,
    S: VerifiedBlobs + Sync + ?Sized,
{
    // Every directory a creation needs, ancestors included, sorted so a
    // parent precedes its children ("a" < "a/b"). Manifests record no
    // directories, so an empty one is not part of any checkpoint.
    let mut dirs: BTreeSet<&str> = BTreeSet::new();
    for effect in &plan.effects {
        let mut path = effect.path();
        while let Some((parent, _)) = path.rsplit_once('/') {
            if !dirs.insert(parent) {
                break;
            }
            path = parent;
        }
    }
    // Created depth first, holding only the handles on the current path.
    tree.create_dirs(dirs.iter().copied())?;

    // Work units: up to UNIT entries of one directory, written through one
    // open of it, so a writer holds one directory descriptor at a time
    // whatever the number of directories. Units are in plan order of their
    // first entry.
    let effects = &plan.effects;
    let mut by_dir: std::collections::HashMap<&str, Vec<usize>> = std::collections::HashMap::new();
    let mut order: Vec<&str> = Vec::new();
    for (index, effect) in effects.iter().enumerate() {
        let parent = effect.path().rsplit_once('/').map_or("", |(p, _)| p);
        by_dir
            .entry(parent)
            .or_insert_with(|| {
                order.push(parent);
                Vec::new()
            })
            .push(index);
    }
    let mut units: Vec<(&str, Vec<usize>)> = Vec::new();
    for dir in order {
        for chunk in by_dir[dir].chunks(UNIT) {
            units.push((dir, chunk.to_vec()));
        }
    }
    units.sort_by_key(|(_, indices)| indices[0]);

    let tree: &FreshTree<D> = tree;
    let armed = seams_armed();
    let threads = if armed {
        1
    } else {
        options.threads.max(1).min(units.len().max(1))
    };
    let gate = InFlight::new(options.bytes_in_flight);
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let failure: Mutex<Option<(usize, CheckpointError)>> = Mutex::new(None);
    let totals = Mutex::new(FreshReport::default());

    let worker = || {
        let mut mine = FreshReport::default();
        'claims: loop {
            let claim = next.fetch_add(1, Ordering::Relaxed);
            let Some((dir_rel, indices)) = units.get(claim) else {
                break;
            };
            let fail = |index: usize, err: CheckpointError| {
                stop.store(true, Ordering::Relaxed);
                let mut first = failure.lock().unwrap_or_else(|p| p.into_inner());
                if first.as_ref().is_none_or(|(at, _)| index < *at) {
                    *first = Some((index, at_path(err, effects[index].path())));
                }
            };
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let dir = match tree.open_dir(dir_rel) {
                Ok(dir) => dir,
                Err(err) => {
                    fail(indices[0], err);
                    break;
                }
            };
            for &index in indices {
                if stop.load(Ordering::Relaxed) {
                    break 'claims;
                }
                match write_one(&dir, &effects[index], blobs, options, &gate, sync_each) {
                    Ok(Written::File(bytes)) => {
                        mine.files += 1;
                        mine.bytes += bytes;
                    }
                    Ok(Written::Link) => mine.links += 1,
                    Err(err) => {
                        fail(index, err);
                        break 'claims;
                    }
                }
                if armed {
                    crash_point("fresh-tree:mid-write");
                }
            }
        }
        let mut all = totals.lock().unwrap_or_else(|p| p.into_inner());
        all.files += mine.files;
        all.links += mine.links;
        all.bytes += mine.bytes;
    };
    if threads <= 1 {
        worker();
    } else {
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(worker);
            }
        });
    }
    if let Some((_, err)) = failure.into_inner().unwrap_or_else(|p| p.into_inner()) {
        return Err(err);
    }
    let mut report = totals.into_inner().unwrap_or_else(|p| p.into_inner());
    report.directories = tree.directory_count() as u64;
    report.inert = plan
        .conflicts
        .iter()
        .filter_map(|c| match c {
            Conflict::InertByBoundary { path, boundary } => Some((path.clone(), boundary.clone())),
            _ => None,
        })
        .collect();
    Ok(report)
}

enum Written {
    File(u64),
    Link,
}

/// One creation: read, cap and re-hash the blob, then create the file at
/// its final name; or create the link.
fn write_one<D, S>(
    dir: &FreshDir<'_, D>,
    effect: &Effect,
    blobs: &S,
    options: &FreshOptions,
    gate: &InFlight,
    sync_each: bool,
) -> Result<Written, CheckpointError>
where
    D: DirHandle,
    S: VerifiedBlobs + ?Sized,
{
    match effect {
        Effect::CreateLink { path, target } => {
            dir.create_symlink(path, target)?;
            Ok(Written::Link)
        }
        Effect::CreateFile {
            path,
            hash,
            size,
            mode,
        } => {
            let Some(hash) = hash else {
                return Err(error::refusal(
                    "cas/bad-hash",
                    "not a sha256 hex address: undefined",
                    JsonObject::from([("path", JsonValue::Str(path.clone()))]),
                ));
            };
            let hash = ContentHash::new(hash)?;
            // What the memory budget reserves BEFORE the read: the size the
            // manifest claims, or the store knows, or (neither) the cap. A
            // claim the store contradicts, or the bytes contradict, is
            // refused: the budget must not rest on a number that is wrong.
            let known = blobs.size_hint(&hash);
            if let (Some(claimed), Some(known)) = (size, known) {
                if *claimed != known {
                    return Err(size_mismatch(&hash, *claimed, known));
                }
            }
            let expected = size.or(known);
            if let Some(expected) = expected.filter(|&n| n > options.max_blob_bytes) {
                return Err(too_large(&hash, expected, options.max_blob_bytes));
            }
            let _held = gate.reserve(expected.unwrap_or(options.max_blob_bytes));
            let bytes = blobs.read_verified(&hash, options.max_blob_bytes)?;
            if bytes.len() as u64 > options.max_blob_bytes {
                return Err(too_large(&hash, bytes.len() as u64, options.max_blob_bytes));
            }
            if let Some(expected) = expected.filter(|&n| n != bytes.len() as u64) {
                return Err(size_mismatch(&hash, expected, bytes.len() as u64));
            }
            let mode = mode.filter(|_| options.mode_observable);
            dir.write_file_at(path, &bytes, mode, sync_each, options.mtime)?;
            Ok(Written::File(bytes.len() as u64))
        }
        other => Err(error::refusal(
            "materialize/unexpected-effect",
            "a fresh tree only creates files and links",
            JsonObject::from([("path", JsonValue::from(other.path()))]),
        )),
    }
}

/// Materialize `manifest` as the NEW directory `target` (one component) in
/// `parent`: [`stage_new_tree`], then [`StagedTree::place`].
pub fn materialize_new_tree<D, S>(
    parent: &RootedDir<D>,
    target: &str,
    manifest: &TreeManifest,
    blobs: &S,
    options: &FreshOptions,
) -> Result<FreshReport, CheckpointError>
where
    D: DirHandle + Sync,
    S: VerifiedBlobs + Sync + ?Sized,
{
    stage_new_tree(parent, target, manifest, blobs, options)?.place()
}

/// A complete tree in its staging container beside `target`, not yet
/// placed. Dropped without [`Self::place`], it is removed
/// ([`Self::discard`]).
pub struct StagedTree<'p, D: DirHandle> {
    parent: &'p RootedDir<D>,
    target: String,
    container_name: String,
    container: Option<RootedDir<D>>,
    tree: Option<FreshTree<D>>,
    /// Every path the build may have created (the manifest's).
    paths: Vec<String>,
    report: FreshReport,
    durable: bool,
}

/// Build `manifest` as a new tree in a private staging container in
/// `parent`, beside `target` (one component, which must not exist). See the
/// module docs. Refuses `materialize/target-exists` when anything is at
/// `target`, before anything is written. On any failure the staging is
/// removed before the error returns (and the error names it when it could
/// not be).
pub fn stage_new_tree<'p, D, S>(
    parent: &'p RootedDir<D>,
    target: &str,
    manifest: &TreeManifest,
    blobs: &S,
    options: &FreshOptions,
) -> Result<StagedTree<'p, D>, CheckpointError>
where
    D: DirHandle + Sync,
    S: VerifiedBlobs + Sync + ?Sized,
{
    if checkpoint_fs::validate_rel_path(target)?.len() != 1 {
        return Err(error::refusal(
            "materialize/target-invalid",
            format!("the new directory must be one name inside its parent, not {target:?}"),
            JsonObject::from([("target", JsonValue::from(target))]),
        ));
    }
    if parent.metadata(target)?.is_some() {
        return Err(target_exists(target, "exists"));
    }
    let (container_name, container) = parent.create_private_dir(STAGING_PREFIX)?;
    let tree = match container.create_fresh_tree(TREE) {
        Ok(tree) => tree,
        Err(err) => {
            drop(container);
            let cleaned = parent.remove_empty_dir(&container_name);
            return Err(with_leftover(err, cleaned.err(), &container_name));
        }
    };
    let durable = options.durability == Durability::Durable;
    let mut staged = StagedTree {
        parent,
        target: target.to_string(),
        container_name,
        container: Some(container),
        tree: Some(tree),
        paths: manifest
            .entries()
            .iter()
            .map(|e| e.path().to_string())
            .collect(),
        report: FreshReport::default(),
        durable,
    };
    let barrier = checkpoint_fs::FILESYSTEM_SYNC_AVAILABLE;
    let sync_each = durable && !barrier;
    let tree = staged.tree.as_mut().expect("just set");
    let built = fresh_plan(manifest, tree.name_semantics()).and_then(|plan| {
        let mut report = write_fresh_tree(tree, &plan, blobs, options, sync_each)?;
        if durable {
            // Without a filesystem barrier every file was synced as it was
            // written and the directories are synced here; where directories
            // cannot be synced at all (Windows) the answer is the honest
            // `false` (R5), the files having been flushed one by one.
            report.synced = if barrier {
                tree.sync_filesystem()
            } else {
                tree.sync_directories()
            }
            .map_err(|err| {
                error::refusal(
                    "materialize/not-durable",
                    format!(
                        "the new tree could not be made durable ({}); it was not placed",
                        err.message
                    ),
                    JsonObject::from([("code", JsonValue::from(err.code))]),
                )
            })?;
        }
        Ok(report)
    });
    match built {
        Ok(report) => staged.report = report,
        Err(err) => {
            let name = staged.container_name.clone();
            let cleaned = staged.remove();
            return Err(with_leftover(err, cleaned.err(), &name));
        }
    }
    crash_point("fresh-tree:written-unplaced");
    Ok(staged)
}

impl<D: DirHandle> StagedTree<'_, D> {
    /// What was written.
    pub fn report(&self) -> &FreshReport {
        &self.report
    }

    /// The staging container's name in the parent.
    pub fn staging_name(&self) -> &str {
        &self.container_name
    }

    /// The staged tree's root authority (to read it back before placing).
    pub fn tree(&self) -> Option<&RootedDir<D>> {
        self.tree.as_ref().map(FreshTree::root)
    }

    /// Rename the tree to `target` in the parent, as one no-replace rename
    /// between the held container and parent handles: whatever took the
    /// name since [`stage_new_tree`] looked wins (`materialize/target-appeared`,
    /// nothing at it touched, the staging removed). A parent opened by path
    /// whose path no longer names it refuses `materialize/parent-moved` first. Durable: the parent is
    /// synced after the rename. Then the empty container is removed (a
    /// failure there is [`FreshReport::staging_left`], not an error).
    pub fn place(mut self) -> Result<FreshReport, CheckpointError> {
        // Every handle below the tree is closed before it moves (Windows
        // will not rename a directory with open handles inside it).
        let paths = std::mem::take(&mut self.paths);
        let tree = self.tree.take().expect("a staged tree has its tree");
        drop(tree.finish());
        let container = self
            .container
            .take()
            .expect("a staged tree has its container");
        // The parent's path still names the directory held since the start
        // (R2): otherwise the tree would be placed somewhere the path the
        // caller gave no longer leads.
        if let Err(err) = self.parent.revalidate_binding() {
            let cleaned = remove_staged(self.parent, &container, &self.container_name, &paths);
            let err = error::refusal(
                "materialize/parent-moved",
                format!(
                    "the directory the new tree was to be placed in was moved or replaced \
                     while it was written ({}); nothing was placed",
                    err.message
                ),
                JsonObject::from([("target", JsonValue::from(self.target.as_str()))]),
            );
            return Err(with_leftover(err, cleaned.err(), &self.container_name));
        }
        if let Err(err) = container.rename_noreplace_into(TREE, self.parent, &self.target) {
            let appeared = self.parent.metadata(&self.target).ok().flatten().is_some();
            let err = if appeared {
                target_exists(&self.target, "appeared")
            } else {
                error::refusal(
                    "materialize/place-failed",
                    format!(
                        "could not rename the new tree to {:?}: {}",
                        self.target, err.message
                    ),
                    JsonObject::from([("target", JsonValue::from(self.target.as_str()))]),
                )
            };
            // The tree is still in the container: take it down by walking
            // what it holds again, through a fresh look (its handles are
            // closed).
            let cleaned = remove_staged(self.parent, &container, &self.container_name, &paths);
            return Err(with_leftover(err, cleaned.err(), &self.container_name));
        }
        let mut report = std::mem::take(&mut self.report);
        // Through the held handle: the rename was into THIS directory.
        let parent_synced = if self.durable {
            #[cfg(test)]
            if FAIL_PARENT_SYNC.load(Ordering::SeqCst) {
                Some(Err(error::refusal(
                    "fs/io",
                    "injected sync failure",
                    JsonObject::new(),
                )))
            } else {
                Some(self.parent.sync_held_directory())
            }
            #[cfg(not(test))]
            Some(self.parent.sync_held_directory())
        } else {
            None
        };
        crash_point("fresh-tree:placed-staging-left");
        drop(container);
        if self.parent.remove_empty_dir(&self.container_name).is_err() {
            report.staging_left = Some(self.container_name.clone());
        }
        match parent_synced {
            None => {}
            Some(Ok(synced)) => report.synced &= synced,
            // Placed, but the rename may not survive a power loss: the
            // caller asked for a durable tree and is told it is not one.
            Some(Err(err)) => {
                let mut detail = JsonObject::from([
                    ("target", JsonValue::from(self.target.as_str())),
                    ("placed", JsonValue::Bool(true)),
                    ("code", JsonValue::from(err.code)),
                ]);
                detail.set(
                    "staging_left",
                    report
                        .staging_left
                        .clone()
                        .map(JsonValue::from)
                        .unwrap_or(JsonValue::Null),
                );
                let left = report
                    .staging_left
                    .as_deref()
                    .map(|name| {
                        format!(" The empty staging directory {name} beside it is left; remove it.")
                    })
                    .unwrap_or_default();
                return Err(error::refusal(
                    "materialize/placed-not-durable",
                    format!(
                        "the new tree was placed at {:?}, complete and verified, but the \
                         directory holding it could not be synced ({}), so the rename may not \
                         survive a power loss.{left}",
                        self.target, err.message
                    ),
                    detail,
                ));
            }
        }
        Ok(report)
    }

    /// Remove the staged tree and its container without placing it.
    pub fn discard(mut self) -> Result<(), CheckpointError> {
        self.remove()
    }

    fn remove(&mut self) -> Result<(), CheckpointError> {
        let Some(container) = self.container.take() else {
            return Ok(());
        };
        let removed = match self.tree.take() {
            Some(tree) => tree
                .discard(self.paths.iter().map(String::as_str))
                .and_then(|_| container.remove_empty_dir(TREE)),
            None => Ok(()),
        };
        drop(container);
        removed.and_then(|_| self.parent.remove_empty_dir(&self.container_name))
    }
}

impl<D: DirHandle> Drop for StagedTree<'_, D> {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

/// Take down a staged tree whose handles were already closed (a failed
/// placement): reopen it as a fresh look and unlink what the manifest names,
/// then the directories, with `rmdir` only.
fn remove_staged<D: DirHandle>(
    parent: &RootedDir<D>,
    container: &RootedDir<D>,
    container_name: &str,
    paths: &[String],
) -> Result<(), CheckpointError> {
    let tree = container.open_child_root(TREE)?;
    let mut dirs: BTreeSet<&str> = BTreeSet::new();
    for path in paths {
        match tree.metadata(path)? {
            Some(meta) if meta.kind != checkpoint_fs::EntryKind::Dir => {
                tree.remove_entry(path)?;
            }
            _ => {}
        }
        let mut path = path.as_str();
        while let Some((dir, _)) = path.rsplit_once('/') {
            if !dirs.insert(dir) {
                break;
            }
            path = dir;
        }
    }
    let mut dirs: Vec<&str> = dirs.into_iter().collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.matches('/').count()));
    for dir in dirs {
        if tree.metadata(dir)?.is_some() {
            tree.remove_empty_dir(dir)?;
        }
    }
    drop(tree);
    container.remove_empty_dir(TREE)?;
    parent.remove_empty_dir(container_name)
}

fn too_large(hash: &ContentHash, size: u64, limit: u64) -> CheckpointError {
    error::refusal(
        "reconcile/blob-too-large",
        "blob exceeds the materialization read cap",
        JsonObject::from([
            ("hash", JsonValue::Str(hash.as_str().to_string())),
            ("size", JsonValue::Int(size as i64)),
            ("limit", JsonValue::Int(limit as i64)),
        ]),
    )
}

fn size_mismatch(hash: &ContentHash, claimed: u64, actual: u64) -> CheckpointError {
    error::refusal(
        "materialize/size-mismatch",
        format!(
            "the checkpoint says object {} is {claimed} bytes and the store holds {actual}; \
             nothing was placed",
            hash.as_str()
        ),
        JsonObject::from([
            ("hash", JsonValue::Str(hash.as_str().to_string())),
            ("claimed", JsonValue::Int(claimed as i64)),
            ("actual", JsonValue::Int(actual as i64)),
        ]),
    )
}

fn target_exists(target: &str, how: &str) -> CheckpointError {
    let (code, message) = if how == "appeared" {
        (
            "materialize/target-appeared",
            format!(
                "{target:?} appeared while the new tree was being built; nothing at it was \
                 touched or replaced, and the tree was not placed"
            ),
        )
    } else {
        (
            "materialize/target-exists",
            format!(
                "{target:?} already exists; materialize only creates a new directory and never \
                 writes into or replaces an existing one. Nothing was written"
            ),
        )
    };
    error::refusal(
        code,
        message,
        JsonObject::from([("target", JsonValue::from(target))]),
    )
}

/// Add the staging container to an error when it could not be removed.
fn with_leftover(
    mut err: CheckpointError,
    cleanup: Option<CheckpointError>,
    container: &str,
) -> CheckpointError {
    if let Some(cleanup) = cleanup {
        err.message = format!(
            "{}. The staging directory {container} beside it could not be removed ({}): \
             nothing reads it; remove it",
            err.message, cleanup.message
        );
        err.detail
            .set("staging_left", JsonValue::from(container.to_string()));
    }
    err
}

/// Put the failing path on an error that does not carry one.
fn at_path(mut err: CheckpointError, path: &str) -> CheckpointError {
    if err.detail.get("path").is_none() {
        err.detail.set("path", JsonValue::from(path));
    }
    err
}

/// Bytes of blob content in memory at once, bounded. A reservation larger
/// than the whole budget waits until nothing else is held, then runs alone.
/// Releasing wakes waiters only when there are any (a condition variable
/// notify is a system call even with nobody waiting).
struct InFlight {
    limit: u64,
    state: Mutex<Held>,
    freed: Condvar,
}

#[derive(Default)]
struct Held {
    bytes: u64,
    waiting: usize,
}

struct Reservation<'a> {
    gate: &'a InFlight,
    bytes: u64,
}

impl InFlight {
    fn new(limit: u64) -> Self {
        InFlight {
            limit,
            state: Mutex::new(Held::default()),
            freed: Condvar::new(),
        }
    }

    fn reserve(&self, bytes: u64) -> Reservation<'_> {
        let mut held = self.state.lock().unwrap_or_else(|p| p.into_inner());
        while held.bytes > 0 && held.bytes.saturating_add(bytes) > self.limit {
            held.waiting += 1;
            held = self.freed.wait(held).unwrap_or_else(|p| p.into_inner());
            held.waiting -= 1;
        }
        held.bytes += bytes;
        Reservation { gate: self, bytes }
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.bytes == 0 {
            return;
        }
        let mut held = self.gate.state.lock().unwrap_or_else(|p| p.into_inner());
        held.bytes -= self.bytes;
        let wake = held.waiting > 0;
        drop(held);
        if wake {
            self.gate.freed.notify_all();
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod placement_tests {
    use super::*;

    struct One(Vec<u8>);
    impl BlobSource for &One {
        fn read_blob(&self, _hash: &ContentHash) -> Result<Vec<u8>, CheckpointError> {
            Ok(self.0.clone())
        }
    }

    /// Review item 5: a parent sync that failed after the rename returned a
    /// plain I/O error, with the tree placed and its container left. It is
    /// the typed `materialize/placed-not-durable`, saying the tree is there,
    /// and the empty container is removed first.
    #[test]
    fn a_failed_parent_sync_after_the_rename_says_placed_not_durable() {
        let base = std::env::temp_dir().join(format!("ckpt-place-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let blob = One(b"x".to_vec());
        let manifest = TreeManifest::new(
            None,
            Vec::new(),
            None,
            vec![crate::ManifestEntry::File {
                path: "f".into(),
                hash: Some(checkpoint_format::sha256_hex(b"x")),
                size: Some(1),
                mode: None,
            }],
        )
        .unwrap();
        let parent = checkpoint_fs::StdRootedDir::open(&base).unwrap();
        FAIL_PARENT_SYNC.store(true, Ordering::SeqCst);
        let result = materialize_new_tree(
            &parent,
            "out",
            &manifest,
            &Rehashing(&blob),
            &FreshOptions::default(),
        );
        FAIL_PARENT_SYNC.store(false, Ordering::SeqCst);
        let err = result.unwrap_err();
        assert_eq!(err.code, "materialize/placed-not-durable");
        assert_eq!(err.detail.get("placed"), Some(&JsonValue::Bool(true)));
        assert_eq!(std::fs::read(base.join("out/f")).unwrap(), b"x");
        let names: Vec<_> = std::fs::read_dir(&base).unwrap().collect();
        assert_eq!(names.len(), 1, "only the placed tree");
        let _ = std::fs::remove_dir_all(&base);
    }
}
