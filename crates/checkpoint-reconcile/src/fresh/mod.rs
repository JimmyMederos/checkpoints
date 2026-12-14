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
//! Every blob is verified before a byte of it is written. The store's own
//! [`checkpoint_cas::BlobReader`] and [`Rehashing`] verify the content address.
//! The Git workspace fast path verifies the Git blob ID from the commit's
//! tree. The writer relies on [`VerifiedBlobs`] for this check and enforces
//! [`FreshOptions::max_blob_bytes`].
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

mod stage;
mod write;
pub use stage::{materialize_new_tree, stage_new_tree, StagedTree};
pub use write::{write_fresh_tree, write_fresh_tree_stat, WrittenStats};

use crate::engine::{default_write_threads, BlobSource, DEFAULT_MAX_BLOB_BYTES};
use crate::manifest::{TreeManifest, TreeObservation};
use crate::plan::{plan_reconcile, Boundary, Effect, ReconcilePlan};
use crate::policy::ReconcilePolicy;
use crate::MODE_OBSERVABLE;
use checkpoint_format::{error, CheckpointError, ContentHash, JsonObject, JsonValue};
use checkpoint_fs::NameSemantics;

/// Every staging container starts with this name. A container left by a
/// crash holds nothing anyone relies on: remove it.
pub const STAGING_PREFIX: &str = ".ckpt-materialize-";

/// Default bound on blob bytes held in memory at once.
pub const DEFAULT_BYTES_IN_FLIGHT: u64 = 256 * 1024 * 1024;

/// Blob bytes checked against their content address or an independent
/// expected identity before being returned. Sources without their own
/// verification must go through [`Rehashing`].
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
    /// While the tree is written, sync one small file just written at most
    /// this often. Syncing a file makes the filesystem's journal commit
    /// every entry created so far (ext4, XFS), so a sync the caller makes
    /// after the tree is written finds little left to commit, instead of
    /// waiting for the whole tree's metadata at once. Only ever syncs more
    /// than `durability` asks; `None` (the default) never does.
    pub commit_every: Option<std::time::Duration>,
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
            commit_every: None,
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
    fresh_plan_for_destination(manifest, names, None)
}

fn fresh_plan_for_destination(
    manifest: &TreeManifest,
    names: NameSemantics,
    apfs: Option<checkpoint_fs::apfs::ApfsNamePolicy>,
) -> Result<ReconcilePlan, CheckpointError> {
    let mut policy = ReconcilePolicy {
        // A new directory has no root identity to match: writing elsewhere
        // is what this is for.
        accept_different_root: true,
        root_override_captured_for: manifest.root_id().map(str::to_string),
        ..ReconcilePolicy::default()
    }
    .for_destination(names);
    if let Some(apfs) = apfs {
        // Native APFS supplies the whole comparison for protected paths.
        policy.apfs_names = Some(apfs);
        policy.fold_boundaries = false;
    }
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
