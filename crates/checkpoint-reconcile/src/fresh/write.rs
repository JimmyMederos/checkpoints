//! Bounded writes into an exclusively created fresh tree.

use super::{FreshOptions, FreshReport, VerifiedBlobs};
use crate::engine::seams_armed;
use crate::plan::{Conflict, Effect, ReconcilePlan};
use checkpoint_format::seam::crash_point;
use checkpoint_format::{error, CheckpointError, ContentHash, JsonObject, JsonValue};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::{FreshDir, FreshTree};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};

/// Entries of one directory written under one open of it, at most: a large
/// directory is split so several writers can share it, and each open costs
/// a reopen from the tree's root and an identity check.
const UNIT: usize = 64;

/// Write every creation of `plan` (from [`super::fresh_plan`]) into `tree`.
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
    write_tree(tree, plan, blobs, options, sync_each, false).map(|(report, _)| report)
}

/// Each regular file [`write_fresh_tree_stat`] wrote: its path and the
/// `fstat` of the descriptor it was written through, after its last change
/// ([`FreshDir::write_file_at_stat`]). In no particular order.
pub type WrittenStats = Vec<(String, std::fs::Metadata)>;

/// [`write_fresh_tree`], also returning the stat of every regular file it
/// wrote, taken on the file's own descriptor (links have none: whoever
/// needs theirs `lstat`s them).
pub fn write_fresh_tree_stat<D, S>(
    tree: &mut FreshTree<D>,
    plan: &ReconcilePlan,
    blobs: &S,
    options: &FreshOptions,
    sync_each: bool,
) -> Result<(FreshReport, WrittenStats), CheckpointError>
where
    D: DirHandle + Sync,
    S: VerifiedBlobs + Sync + ?Sized,
{
    write_tree(tree, plan, blobs, options, sync_each, true)
}

fn write_tree<D, S>(
    tree: &mut FreshTree<D>,
    plan: &ReconcilePlan,
    blobs: &S,
    options: &FreshOptions,
    sync_each: bool,
    stat: bool,
) -> Result<(FreshReport, WrittenStats), CheckpointError>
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
    let pacer = Pacer::new(options.commit_every);
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let failure: Mutex<Option<(usize, CheckpointError)>> = Mutex::new(None);
    let totals = Mutex::new(FreshReport::default());
    let stats: Mutex<WrittenStats> = Mutex::new(Vec::new());

    let worker = || {
        let mut mine = FreshReport::default();
        let mut my_stats: WrittenStats = Vec::new();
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
                match write_one(
                    &dir,
                    &effects[index],
                    blobs,
                    options,
                    &gate,
                    sync_each,
                    &pacer,
                    stat,
                ) {
                    Ok(Written::File(bytes, meta)) => {
                        mine.files += 1;
                        mine.bytes += bytes;
                        if let Some(meta) = meta {
                            my_stats.push((effects[index].path().to_string(), meta));
                        }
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
        drop(all);
        if !my_stats.is_empty() {
            stats
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .append(&mut my_stats);
        }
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
    Ok((
        report,
        stats.into_inner().unwrap_or_else(|p| p.into_inner()),
    ))
}

enum Written {
    /// Bytes written, and the file's stat when it was asked for.
    File(u64, Option<std::fs::Metadata>),
    Link,
}

/// Files at most this large are the ones [`Pacer`] syncs: the sync is for
/// the journal, not for the file's data.
const PACE_FILE_MAX: u64 = 64 * 1024;

/// Hands out one sync of a small file per interval (see
/// [`FreshOptions::commit_every`]), to whichever writer asks first once the
/// interval has passed.
struct Pacer {
    every_ms: u64,
    started: std::time::Instant,
    /// Milliseconds since `started` at which the next sync is due.
    due_ms: std::sync::atomic::AtomicU64,
}

impl Pacer {
    fn new(every: Option<std::time::Duration>) -> Pacer {
        let every_ms = every.map_or(0, |d| d.as_millis().max(1) as u64);
        Pacer {
            every_ms,
            started: std::time::Instant::now(),
            due_ms: std::sync::atomic::AtomicU64::new(every_ms),
        }
    }

    /// Whether this file (of `size` bytes) is to be synced now.
    fn claim(&self, size: u64) -> bool {
        if self.every_ms == 0 || size > PACE_FILE_MAX {
            return false;
        }
        let now = self.started.elapsed().as_millis() as u64;
        let due = self.due_ms.load(Ordering::Relaxed);
        now >= due
            && self
                .due_ms
                .compare_exchange(
                    due,
                    now + self.every_ms,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                )
                .is_ok()
    }
}

/// One creation: read, cap and re-hash the blob, then create the file at
/// its final name; or create the link.
#[allow(clippy::too_many_arguments)]
fn write_one<D, S>(
    dir: &FreshDir<'_, D>,
    effect: &Effect,
    blobs: &S,
    options: &FreshOptions,
    gate: &InFlight,
    sync_each: bool,
    pacer: &Pacer,
    stat: bool,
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
            let sync_each = sync_each || pacer.claim(bytes.len() as u64);
            let meta = if stat {
                Some(dir.write_file_at_stat(path, &bytes, mode, sync_each, options.mtime)?)
            } else {
                dir.write_file_at(path, &bytes, mode, sync_each, options.mtime)?;
                None
            };
            Ok(Written::File(bytes.len() as u64, meta))
        }
        other => Err(error::refusal(
            "materialize/unexpected-effect",
            "a fresh tree only creates files and links",
            JsonObject::from([("path", JsonValue::from(other.path()))]),
        )),
    }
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
