//! Batched object publication: the group-commit twin of
//! [`Publisher::publish_bytes`].
//!
//! `publish_bytes` pays two serial fsyncs per object (staged file, shard
//! directory). A save that mints thousands of new blobs spends nearly all of
//! its wall time waiting on them. [`PublishBatch`] keeps every per-object
//! guarantee but moves the durability barriers to batch boundaries:
//!
//! 1. **stage** - each new object (hash computed from the very bytes,
//!    verify-before-dedup against any occupant of its address, exactly as
//!    `publish_bytes`) is written to a private `tmp/` staging file WITHOUT
//!    fsync;
//! 2. **sync** - once a chunk of staged files is full (and at the end),
//!    every staged file of the chunk is fsynced, concurrently on a bounded
//!    pool of OS threads. Chunks are handed to ONE background worker, so
//!    the fsync wait overlaps the caller's continued capture/hashing;
//! 3. **rename** - only after ALL files of the chunk are durable, each is
//!    promoted into `objects/<hh>/<hash>` (same authority-held rename and
//!    post-promote verification as `publish_bytes`), concurrently;
//! 4. **dirs** - when the batch ends, every touched shard directory is
//!    fsynced exactly once, concurrently.
//!
//! # Crash-safety law
//!
//! [`Publisher::with_batch`] returns `Ok` only when every object is durable
//! at its address (content fsynced before its rename; rename made durable by
//! the shard directory fsync). The save path runs the whole capture inside
//! `with_batch`, so it returns BEFORE any manifest or record is published: a
//! record can never be visible while an object it references is not durable.
//! A crash at any earlier point leaves only (a) staged tmp files, (b) whole,
//! byte-verifiable objects at their addresses whose directory entry may not
//! be durable yet - both are harmless orphans reclaimed by GC / tmp
//! cleanup, never referenced by a record. No object is renamed before its
//! bytes are synced, so a post-crash object at its address is never torn.
//!
//! Corrupt occupants take the unchanged repair path (delegated to
//! [`Publisher::publish_bytes`], fully durable on its own). A failed or
//! abandoned batch sweeps every not-yet-promoted staging file.
//!
//! The four batch boundaries are crash seams: `save:batch-staged-unsynced`,
//! `save:batch-synced-unrenamed`, `save:batch-renamed-dirs-unsynced`,
//! `save:batch-dirs-synced-record-unwritten`.

use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex};

use super::*;
use checkpoint_fs::{PlatformDir, StagedPublication};

/// Staged files per chunk (one fd each while held). Up to three chunks can
/// be open at once (filling, queued, being flushed): 3 * 128 stays well
/// under the common 1024 soft fd limit.
const CHUNK_OBJECTS: usize = 128;
/// Upper bound on fsync/rename threads per phase.
const MAX_THREADS: usize = 16;

struct Pending<'p> {
    staged: StagedPublication<'p, PlatformDir>,
    hash: ContentHash,
    size: u64,
}

type Failure = Arc<Mutex<Option<CheckpointError>>>;

fn take_failure(failure: &Failure) -> Option<CheckpointError> {
    failure.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// A group of object publications sharing durability barriers. Obtained
/// inside [`Publisher::with_batch`]; see the module doc.
pub struct PublishBatch<'p> {
    publisher: &'p Publisher,
    pending: Vec<Pending<'p>>,
    /// Hashes staged or handed off by this batch.
    seen: HashSet<String>,
    to_worker: SyncSender<Vec<Pending<'p>>>,
    failure: Failure,
}

fn thread_count(items: usize) -> usize {
    let cpus = std::thread::available_parallelism().map_or(4, |n| n.get());
    cpus.min(MAX_THREADS).min(items).max(1)
}

/// Run `work` over `items` on a bounded scoped thread pool; first error wins
/// and stops the remaining workers from starting new items.
fn run_parallel<T: Send>(
    items: Vec<T>,
    work: impl Fn(T) -> Result<(), CheckpointError> + Sync,
) -> Result<(), CheckpointError> {
    let threads = thread_count(items.len());
    if threads <= 1 {
        for item in items {
            work(item)?;
        }
        return Ok(());
    }
    let queue = Mutex::new(items.into_iter());
    let failed = AtomicBool::new(false);
    let first_error: Mutex<Option<CheckpointError>> = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                if failed.load(Ordering::Relaxed) {
                    return;
                }
                let next = queue.lock().unwrap_or_else(|e| e.into_inner()).next();
                let Some(item) = next else { return };
                if let Err(error) = work(item) {
                    failed.store(true, Ordering::Relaxed);
                    let mut slot = first_error.lock().unwrap_or_else(|e| e.into_inner());
                    slot.get_or_insert(error);
                    return;
                }
            });
        }
    });
    match first_error.into_inner().unwrap_or_else(|e| e.into_inner()) {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// No per-object fsync and no per-object seams (the batch owns both); the
/// post-promote content proof is kept.
fn batch_options(hash_hex: &str, size: u64) -> PublishOptions<'_> {
    PublishOptions {
        fsync: false,
        on_boundary: None,
        on_pre_promote: None,
        expected_content: Some(ContentExpectation {
            sha256_hex: hash_hex,
            budget: ByteBudget {
                role: "cas-object",
                bytes: size,
            },
        }),
    }
}

impl Publisher {
    /// Run `work` with a [`PublishBatch`]. When this returns `Ok`, every
    /// object `work` published through the batch is durable at its address
    /// (files fsynced before their renames; shard directories fsynced once
    /// after). Anything that references those objects must be published
    /// AFTER this call returns. On any error the unpromoted staging files
    /// are swept; already-renamed objects are harmless unreferenced orphans.
    pub fn with_batch<R>(
        &self,
        work: impl FnOnce(&mut PublishBatch<'_>) -> Result<R, CheckpointError>,
    ) -> Result<R, CheckpointError> {
        let failure: Failure = Arc::new(Mutex::new(None));
        let (shards, result) = std::thread::scope(|scope| {
            let (to_worker, from_caller) = sync_channel::<Vec<Pending<'_>>>(1);
            let worker_failure = Arc::clone(&failure);
            let worker = scope.spawn(move || {
                let mut shards = BTreeSet::new();
                for chunk in from_caller {
                    let broken = worker_failure
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_some();
                    if broken {
                        // Dropping the chunk sweeps its staging files.
                        continue;
                    }
                    if let Err(error) = self.process_chunk(chunk, &mut shards) {
                        worker_failure
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get_or_insert(error);
                    }
                }
                shards
            });
            let mut batch = PublishBatch {
                publisher: self,
                pending: Vec::new(),
                seen: HashSet::new(),
                to_worker,
                failure: Arc::clone(&failure),
            };
            let result = work(&mut batch).and_then(|value| batch.hand_off().map(|()| value));
            // Dropping the batch closes the channel and ends the worker;
            // unsent staged files are swept by their Drop.
            drop(batch);
            let shards = worker
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            (shards, result)
        });
        let value = result?;
        if let Some(error) = take_failure(&failure) {
            return Err(error);
        }
        if shards.is_empty() {
            return Ok(value);
        }
        let root = &self.root;
        // Each touched shard directory is fsynced exactly once.
        run_parallel(shards.into_iter().collect(), |shard| {
            root.sync_directory(&format!("objects/{shard}")).map(|_| ())
        })?;
        // A shard directory created during this batch is itself a new entry
        // in `objects/`; syncing the shard does not make that entry durable,
        // so `objects/` is synced once as well. One fsync per batch.
        root.sync_directory("objects")?;
        crate::seam::crash_point("save:batch-dirs-synced-record-unwritten");
        Ok(value)
    }

    /// Worker side: fsync the whole chunk, then rename it into place.
    fn process_chunk(
        &self,
        chunk: Vec<Pending<'_>>,
        shards: &mut BTreeSet<String>,
    ) -> Result<(), CheckpointError> {
        if chunk.is_empty() {
            return Ok(());
        }
        crate::seam::crash_point("save:batch-staged-unsynced");
        run_parallel(chunk.iter().collect(), |p| p.staged.sync_file())?;
        crate::seam::crash_point("save:batch-synced-unrenamed");
        for p in &chunk {
            shards.insert(p.hash.shard().to_string());
        }
        run_parallel(chunk, |p| {
            let options = batch_options(p.hash.as_str(), p.size);
            let shard_rel = format!("objects/{}", p.hash.shard());
            p.staged
                .promote(&shard_rel, p.hash.as_str(), options)
                .map(|_| ())
        })?;
        crate::seam::crash_point("save:batch-renamed-dirs-unsynced");
        Ok(())
    }
}

impl<'p> PublishBatch<'p> {
    /// Cheap, non-authoritative: is an object with this hash already staged
    /// by this batch, or does a regular file of exactly `size` bytes sit at
    /// its address? An lstat, never a read; `false` is always safe.
    pub fn holds(&self, hash: &str, size: u64) -> bool {
        if self.seen.contains(hash) {
            return true;
        }
        let Ok(hash) = ContentHash::new(hash.to_string()) else {
            return false;
        };
        let path = self
            .publisher
            .paths()
            .objects_dir
            .join(hash.shard())
            .join(hash.as_str());
        std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() == size)
    }

    /// Batched [`Publisher::publish_bytes`]: same hash, same
    /// verify-before-dedup, same receipt shape. A fresh object is only
    /// STAGED here; it is durable and visible at its address once
    /// [`Publisher::with_batch`] returns (the receipt's `deduped: false`
    /// therefore promises publication by then, not before).
    pub fn publish_bytes(
        &mut self,
        label: &str,
        bytes: &[u8],
    ) -> Result<PublishedReceipt, CheckpointError> {
        if let Some(error) = take_failure(&self.failure) {
            return Err(error);
        }
        let hash = ContentHash::new(sha256_hex(bytes))?;
        let size = bytes.len() as u64;
        if self.seen.contains(hash.as_str()) {
            // Already staged/promoted by this batch; durable when it ends.
            return Ok(PublishedReceipt {
                hash,
                size,
                deduped: true,
                repaired: None,
            });
        }
        match self.publisher.verified_object_at_address(&hash, size)? {
            AddressVerdict::Verified => {
                return Ok(PublishedReceipt {
                    hash,
                    size,
                    deduped: true,
                    repaired: None,
                });
            }
            // Damaged occupant: the full quarantine-and-republish protocol,
            // durable on its own, is not re-implemented here.
            AddressVerdict::Corrupt => return self.publisher.publish_bytes(label, bytes),
            AddressVerdict::Absent => {}
        }

        let options = batch_options(hash.as_str(), size);
        let staging = try_staging_name(self.publisher.entropy.as_ref(), label)?;
        let staged = self
            .publisher
            .root
            .stage_named_publication("tmp", &staging, bytes, options)?;
        self.seen.insert(hash.as_str().to_string());
        self.pending.push(Pending {
            staged,
            hash: hash.clone(),
            size,
        });
        if self.pending.len() >= CHUNK_OBJECTS {
            self.hand_off()?;
        }
        Ok(PublishedReceipt {
            hash,
            size,
            deduped: false,
            repaired: None,
        })
    }

    /// Queue the filling chunk for the worker (blocks while the worker is
    /// busy and one chunk is already queued: bounded open files).
    fn hand_off(&mut self) -> Result<(), CheckpointError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::take(&mut self.pending);
        if self.to_worker.send(chunk).is_err() {
            // The worker only ends early by panicking (this side still owns
            // the sender), and `with_batch` re-raises that panic at join.
            // A recorded failure, if any, is the more useful answer now.
            if let Some(error) = take_failure(&self.failure) {
                return Err(error);
            }
        }
        Ok(())
    }
}
