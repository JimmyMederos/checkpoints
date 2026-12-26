//! Batched object publication: the group-commit twin of
//! [`Publisher::publish_bytes`].
//!
//! `publish_bytes` pays serial fsyncs for each staged file and its rename
//! parents. A save that mints thousands of new blobs spends nearly all of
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
//!    fsynced exactly once, concurrently. On Linux and macOS the held
//!    staging parents also get a barrier shared by loose objects and packs.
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
//! Repairs preserve the damaged bytes and publish the replacement
//! immediately. On Linux only their staging-parent barrier joins the
//! batch. A failed or abandoned batch sweeps unpromoted staging files.
//!
//! The four batch boundaries are crash seams: `save:batch-staged-unsynced`,
//! `save:batch-synced-unrenamed`, `save:batch-renamed-dirs-unsynced`,
//! `save:batch-dirs-synced-record-unwritten`.
//!
//! # Packs
//!
//! In a store whose schema allows packs (2.x and later), objects smaller than
//! [`PACK_OBJECT_LIMIT`] do not become files at all: they are appended to a
//! pack streamed under `tmp/` (see [`super::packs`]). That removes the
//! per-object open/write/close, the per-object rename, and the per-object
//! stat of the "do we already hold it?" question (answered from the
//! in-memory pack index). The pack is fsynced, renamed no-replace into
//! `objects/pack/` and the directory fsynced before `with_batch` returns, so
//! the batch law is unchanged. Merging small packs is NOT part of a batch:
//! it needs the store lock, which a batch does not hold (see
//! [`Publisher::consolidate_packs`]). Larger objects (and every object in a 1.x
//! store) take the loose path above.
//!
//! # Threads
//!
//! One background worker per batch does the fsync/rename work, and, only if
//! loose objects need it, ONE pool of helper threads that lives for the
//! whole batch. No thread is ever created per chunk.

use std::collections::{BTreeSet, HashSet};
use std::sync::mpsc::{channel, sync_channel, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::Scope;

use super::packs::{now_ms, FinishedPack, PackDirState, PackWriter};
use super::*;
use checkpoint_cas::pack::{
    hex_from_raw, raw_from_hex, PackSet, RawHash, PACK_DIR, PACK_OBJECT_LIMIT, PACK_TARGET_BYTES,
};
use checkpoint_format::Sha256;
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

/// Work handed to the background worker.
enum Work<'p> {
    /// A full chunk of staged loose objects.
    Loose(Vec<Pending<'p>>),
    /// A finished pack.
    Pack(FinishedPack<'p>),
    /// Immediate loose repairs share one staging-parent barrier.
    #[cfg(target_os = "linux")]
    RepairParent(checkpoint_fs::PlatformRootedDir),
    /// Directories holding objects this batch found already present and
    /// relied on without writing them (see `PublishBatch::dedup_shards`).
    Dedup {
        shards: BTreeSet<String>,
        pack_dir: bool,
    },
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
    /// All loose files stage through this held Linux directory. Packs can
    /// have acquired another handle if the staging name moved meanwhile.
    #[cfg(target_os = "linux")]
    loose_staging: Option<checkpoint_fs::rooted::PublicationStaging<'p, PlatformDir>>,
    #[cfg(target_os = "linux")]
    repair_parent_registered: bool,
    /// Hashes staged, packed or handed off by this batch.
    seen: HashSet<String>,
    to_worker: SyncSender<Work<'p>>,
    failure: Failure,
    /// The store's packs as of the batch start; `None` when this store may
    /// not hold packs (1.x schema) and every object is written loose.
    packs: Option<Arc<PackSet>>,
    packer: PackWriter<'p>,
    written_at_ms: u64,
    /// Shard directories of loose objects this batch deduped against
    /// without writing them. Whoever wrote such an object may have died
    /// between its rename and the directory fsync, so the entry the save
    /// is about to rely on may not be durable; the batch fsyncs each of
    /// these directories once before it returns.
    dedup_shards: BTreeSet<String>,
    /// The same for a hit in a pack that predates the batch.
    dedup_pack_dir: bool,
}

fn thread_count(items: usize) -> usize {
    let cpus = std::thread::available_parallelism().map_or(4, |n| n.get());
    cpus.min(MAX_THREADS).min(items).max(1)
}

type Job<'s> = Box<dyn FnOnce() + Send + 's>;

/// The batch's helper threads: created the first time a phase has more than
/// one item, then reused for every later phase, until the batch ends.
struct Pool<'scope, 'env> {
    scope: &'scope Scope<'scope, 'env>,
    jobs: Option<Sender<Job<'scope>>>,
}

impl<'scope, 'env> Pool<'scope, 'env> {
    fn new(scope: &'scope Scope<'scope, 'env>) -> Self {
        Pool { scope, jobs: None }
    }

    fn sender(&mut self) -> &Sender<Job<'scope>> {
        let scope = self.scope;
        self.jobs.get_or_insert_with(|| {
            let (tx, rx) = channel::<Job<'scope>>();
            let rx = Arc::new(Mutex::new(rx));
            for _ in 0..thread_count(MAX_THREADS) {
                let rx = Arc::clone(&rx);
                scope.spawn(move || loop {
                    let job = rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    match job {
                        Ok(job) => job(),
                        Err(_) => return,
                    }
                });
            }
            tx
        })
    }

    /// Run `work` over every item on the pool and wait for ALL of them
    /// (items are owned by their jobs; nothing may be left running when the
    /// caller moves on). The first error wins.
    fn run<T, R, W>(&mut self, items: Vec<T>, work: W) -> Result<Vec<R>, CheckpointError>
    where
        T: Send + 'scope,
        R: Send + 'scope,
        W: Fn(T) -> Result<R, CheckpointError> + Send + Copy + 'scope,
    {
        if items.len() <= 1 || thread_count(items.len()) <= 1 {
            return items.into_iter().map(work).collect();
        }
        let (results_tx, results_rx) = channel::<Result<R, CheckpointError>>();
        let count = items.len();
        let sender = self.sender();
        for item in items {
            let results_tx = results_tx.clone();
            let job: Job<'scope> = Box::new(move || {
                let _ = results_tx.send(work(item));
            });
            if sender.send(job).is_err() {
                break;
            }
        }
        drop(results_tx);
        let mut out = Vec::with_capacity(count);
        let mut first_error = None;
        for result in results_rx {
            match result {
                Ok(value) => out.push(value),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(out),
        }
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

/// What the worker learned, for the end-of-batch directory barriers.
#[derive(Default)]
struct WorkerDone {
    /// Shard directories that gained a rename in this batch.
    shards: BTreeSet<String>,
    /// Shard directories already ensured (with mkdir-time parent sync on Linux)
    /// during this batch.
    #[cfg(target_os = "linux")]
    known_shards: HashSet<String>,
    /// Shard directories of objects relied on but not written; unlike
    /// `shards` they may have been removed meanwhile (a collection), which
    /// is the save's lock-time recheck to repair, not a failure here.
    dedup_shards: BTreeSet<String>,
    pack_dir: PackDirState,
    /// `objects/pack` holds a pack this batch relied on but did not write.
    dedup_pack_dir: bool,
}

impl WorkerDone {
    fn needs_dir_sync(&self) -> bool {
        #[cfg(target_os = "linux")]
        if self.pack_dir.has_staging_parents() {
            return true;
        }
        self.needs_destination_sync()
    }

    fn needs_destination_sync(&self) -> bool {
        !self.shards.is_empty()
            || self.pack_dir.dirty
            || !self.dedup_shards.is_empty()
            || self.dedup_pack_dir
    }
}

impl Publisher {
    /// Run `work` with a [`PublishBatch`]. When this returns `Ok`, every
    /// object `work` published through the batch is durable and findable:
    /// loose files fsynced before their renames with their shard
    /// directories fsynced once after; packs fsynced, renamed into
    /// `objects/pack/` and that directory fsynced. Anything that references
    /// those objects must be published AFTER this call returns. On any error
    /// the unpromoted staging files are swept; already-renamed objects and
    /// packs are harmless unreferenced orphans.
    pub fn with_batch<R>(
        &self,
        work: impl FnOnce(&mut PublishBatch<'_>) -> Result<R, CheckpointError>,
    ) -> Result<R, CheckpointError> {
        let failure: Failure = Arc::new(Mutex::new(None));
        // Pack-capable store: load (or incrementally refresh) the pack set
        // once for the whole batch.
        let packs = if self.packs_enabled() {
            Some(self.blob_reader()?.refresh_pack_set()?)
        } else {
            None
        };
        let result = std::thread::scope(|scope| {
            let (to_worker, from_caller) = sync_channel::<Work<'_>>(1);
            let worker_failure = Arc::clone(&failure);
            let worker = scope.spawn(move || {
                let mut done = WorkerDone::default();
                let mut pool = Pool::new(scope);
                for item in from_caller {
                    let broken = worker_failure
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_some();
                    if broken {
                        // Dropping the item sweeps its staging files.
                        continue;
                    }
                    if let Err(error) = self.process_work(item, &mut pool, &mut done) {
                        worker_failure
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get_or_insert(error);
                    }
                }
                let broken = worker_failure
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some();
                // Anything to fsync, whether this batch renamed it or only
                // relied on it: the dirs-synced seam below means "every
                // entry the record will name is durable".
                let wrote = done.needs_dir_sync();
                if !broken {
                    if let Err(error) = self.finish_dirs(&mut pool, &mut done) {
                        worker_failure
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get_or_insert(error);
                    }
                }
                wrote
            });
            let mut batch = PublishBatch {
                publisher: self,
                pending: Vec::new(),
                #[cfg(target_os = "linux")]
                loose_staging: None,
                #[cfg(target_os = "linux")]
                repair_parent_registered: false,
                seen: HashSet::new(),
                to_worker,
                failure: Arc::clone(&failure),
                packs,
                packer: PackWriter::new(self, PACK_TARGET_BYTES),
                written_at_ms: now_ms(),
                dedup_shards: BTreeSet::new(),
                dedup_pack_dir: false,
            };
            let result = work(&mut batch).and_then(|value| {
                batch.hand_off()?;
                batch.hand_off_pack()?;
                batch.hand_off_dedup()?;
                Ok(value)
            });
            // Dropping the batch closes the channel and ends the worker;
            // unsent staged files are swept by their Drop.
            drop(batch);
            let wrote = worker
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            (result, wrote)
        });
        let (result, wrote) = result;
        let value = result?;
        if let Some(error) = take_failure(&failure) {
            return Err(error);
        }
        if wrote {
            crate::seam::crash_point("save:batch-dirs-synced-record-unwritten");
        }
        // No pack merge here: a batch holds no store lock, and a merge that
        // overlapped a collection's inventory or another merge would be
        // unsynchronised. The save that publishes the record merges, under
        // its lock ([`Publisher::consolidate_packs`]).
        Ok(value)
    }

    /// Worker side: make one unit of staged work durable and visible.
    fn process_work<'s>(
        &self,
        work: Work<'s>,
        pool: &mut Pool<'s, '_>,
        done: &mut WorkerDone,
    ) -> Result<(), CheckpointError> {
        match work {
            Work::Loose(chunk) => self.process_chunk(chunk, pool, done),
            Work::Pack(pack) => self
                .finalize_pack(pack, &mut done.pack_dir, true)
                .map(|_| ()),
            #[cfg(target_os = "linux")]
            Work::RepairParent(parent) => {
                done.pack_dir.track_held_staging_parent(parent);
                Ok(())
            }
            Work::Dedup { shards, pack_dir } => {
                done.dedup_shards.extend(shards);
                done.dedup_pack_dir |= pack_dir;
                Ok(())
            }
        }
    }

    /// Worker side: fsync the whole chunk, then rename it into place.
    fn process_chunk<'s>(
        &self,
        chunk: Vec<Pending<'s>>,
        pool: &mut Pool<'s, '_>,
        done: &mut WorkerDone,
    ) -> Result<(), CheckpointError> {
        if chunk.is_empty() {
            return Ok(());
        }
        crate::seam::crash_point("save:batch-staged-unsynced");
        let chunk = pool.run(chunk, |p| p.staged.sync_file().map(|()| p))?;
        crate::seam::crash_point("save:batch-synced-unrenamed");
        #[cfg(target_os = "linux")]
        done.pack_dir.track_staging_parent(&chunk[0].staged)?;
        // Every shard this chunk needs that this batch has not made yet is
        // created first, then `objects/` is synced once for all of them,
        // before any rename into them (#82).
        #[cfg(target_os = "linux")]
        let mut new_shards: Vec<String> = Vec::new();
        for p in &chunk {
            done.shards.insert(p.hash.shard().to_string());
            #[cfg(target_os = "linux")]
            if !done.known_shards.contains(p.hash.shard()) {
                let rel = format!("objects/{}", p.hash.shard());
                if !new_shards.contains(&rel) {
                    new_shards.push(rel);
                }
            }
            #[cfg(target_os = "macos")]
            done.pack_dir.track_staging_parent(&p.staged)?;
        }
        #[cfg(target_os = "linux")]
        if !new_shards.is_empty() {
            self.root.ensure_dirs_for_publish(&new_shards)?;
            for p in &chunk {
                done.known_shards.insert(p.hash.shard().to_string());
            }
        }
        pool.run(chunk, |p| {
            let options = batch_options(p.hash.as_str(), p.size);
            let shard_rel = format!("objects/{}", p.hash.shard());
            p.staged
                .promote(&shard_rel, p.hash.as_str(), options)
                .map(|_| ())
        })?;
        crate::seam::crash_point("save:batch-renamed-dirs-unsynced");
        Ok(())
    }

    /// Worker side, once the last unit is done: the directory barriers.
    /// Sync touched shard and pack directories, their containing `objects/`
    /// directory, and on Linux and macOS the staging parents of the renames.
    fn finish_dirs<'s>(
        &'s self,
        pool: &mut Pool<'s, '_>,
        done: &mut WorkerDone,
    ) -> Result<(), CheckpointError> {
        if !done.needs_destination_sync() {
            // An immediate repair already synced its destination. A batch
            // with only repairs owes just the held staging-parent barrier.
            #[cfg(target_os = "linux")]
            return done.pack_dir.sync_staging_parents();
            #[cfg(not(target_os = "linux"))]
            return Ok(());
        }
        let root = &self.root;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let relied_on_existing = !done.dedup_shards.is_empty() || done.dedup_pack_dir;
        // A directory is fsynced once however many reasons it has.
        let renamed = std::mem::take(&mut done.shards);
        let relied: Vec<String> = std::mem::take(&mut done.dedup_shards)
            .into_iter()
            .filter(|shard| !renamed.contains(shard))
            .collect();
        let shards: Vec<String> = renamed.into_iter().collect();
        pool.run(shards, move |shard| {
            root.sync_directory(&format!("objects/{shard}")).map(|_| ())
        })?;
        pool.run(relied, move |shard| {
            let rel = format!("objects/{shard}");
            // Gone since the dedup decision: nothing to make durable, and
            // the lock-time recheck republishes what the record needs.
            if root.metadata(&rel)?.is_none() {
                return Ok(());
            }
            root.sync_directory(&rel).map(|_| ())
        })?;
        #[cfg(target_os = "linux")]
        self.sync_pack_destination(&done.pack_dir)?;
        #[cfg(not(target_os = "linux"))]
        self.sync_pack_dirs(&done.pack_dir)?;
        #[cfg(target_os = "macos")]
        if relied_on_existing {
            // A previous publication may have stopped before syncing tmp/.
            root.sync_directory_if_present("tmp")?;
        }
        if done.dedup_pack_dir && !done.pack_dir.dirty && root.metadata(PACK_DIR)?.is_some() {
            root.sync_directory(PACK_DIR)?;
        }
        root.sync_directory("objects")?;
        #[cfg(target_os = "macos")]
        root.sync_directory("")?;
        #[cfg(target_os = "linux")]
        {
            if relied_on_existing {
                done.pack_dir.track_reused_staging_parent(root)?;
            }
            done.pack_dir.sync_staging_parents()?;
        }
        Ok(())
    }
}

impl<'p> PublishBatch<'p> {
    pub(crate) fn allows_files_v2(&self) -> bool {
        self.publisher
            .store_config()
            .is_ok_and(|config| config.allows_files_v2())
    }

    /// Cheap, non-authoritative: is an object with this hash already staged
    /// by this batch, or already held at the right size? For a small object
    /// in a pack-capable store that is the in-memory pack index (no
    /// syscall); otherwise an lstat of the loose address, never a read.
    /// `false` is always safe.
    ///
    /// A `true` answer for an object this batch did not write is a promise
    /// that the batch makes the directory entry durable before it returns
    /// (see `dedup_shards`).
    pub fn holds(&mut self, hash: &str, size: u64) -> bool {
        if self.seen.contains(hash) {
            return true;
        }
        if let Some(set) = &self.packs {
            if size < PACK_OBJECT_LIMIT {
                let held = raw_from_hex(hash)
                    .and_then(|raw| set.size_of(&raw))
                    .is_some_and(|len| len == size);
                if held {
                    self.dedup_pack_dir = true;
                }
                return held;
            }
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
        let held = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() == size);
        if held {
            self.dedup_shards.insert(hash.shard().to_string());
        }
        held
    }

    /// Batched [`Publisher::publish_bytes`]: same hash, same
    /// verify-before-dedup, same receipt shape. A fresh object is only
    /// STAGED here; it is durable and visible once
    /// [`Publisher::with_batch`] returns (the receipt's `deduped: false`
    /// therefore promises publication by then, not before).
    pub fn publish_bytes(
        &mut self,
        label: &str,
        bytes: &[u8],
    ) -> Result<PublishedReceipt, CheckpointError> {
        let raw: RawHash = Sha256::digest(bytes);
        self.publish_hashed(label, bytes, raw)
    }

    /// [`Self::publish_bytes`] for a caller that already holds the sha256
    /// of exactly these bytes (capture hashes every file once while it
    /// streams the stable read; hashing the same bytes again here would
    /// double the CPU of a cold save). `sha256_hex` MUST have been computed
    /// from `bytes` themselves, in this process, after the final read: it is
    /// trusted for the pack path (a wrong hash would store bytes under the
    /// wrong address until `verify`/read-time checks catch it) and a loose
    /// object is still proven against it after promotion.
    pub fn publish_bytes_prehashed(
        &mut self,
        label: &str,
        bytes: &[u8],
        sha256_hex: &str,
    ) -> Result<PublishedReceipt, CheckpointError> {
        // A malformed claim is never trusted: hash the bytes ourselves.
        let Some(raw) = raw_from_hex(sha256_hex) else {
            return self.publish_bytes(label, bytes);
        };
        debug_assert_eq!(
            raw,
            Sha256::digest(bytes),
            "prehash does not match the bytes"
        );
        self.publish_hashed(label, bytes, raw)
    }

    fn publish_hashed(
        &mut self,
        label: &str,
        bytes: &[u8],
        raw: RawHash,
    ) -> Result<PublishedReceipt, CheckpointError> {
        if let Some(error) = take_failure(&self.failure) {
            return Err(error);
        }
        let hash = ContentHash::new(hex_from_raw(&raw))?;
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
        if self.packs.is_some() && size < PACK_OBJECT_LIMIT {
            return self.publish_packed(hash, raw, bytes);
        }
        match self.publisher.verified_object_at_address(&hash, bytes)? {
            AddressVerdict::Verified => {
                self.dedup_shards.insert(hash.shard().to_string());
                return Ok(PublishedReceipt {
                    hash,
                    size,
                    deduped: true,
                    repaired: None,
                });
            }
            #[cfg(not(target_os = "linux"))]
            AddressVerdict::Corrupt => return self.publisher.publish_bytes(label, bytes),
            #[cfg(target_os = "linux")]
            AddressVerdict::Corrupt => return self.repair_loose_object(label, bytes, hash),
            AddressVerdict::Absent => {}
        }

        let options = batch_options(hash.as_str(), size);
        let staging = try_staging_name(self.publisher.entropy.as_ref(), label)?;
        #[cfg(target_os = "linux")]
        let staged = self
            .loose_staging()?
            .stage_named(&staging, bytes, options)?;
        #[cfg(not(target_os = "linux"))]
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

    #[cfg(target_os = "linux")]
    fn loose_staging(
        &mut self,
    ) -> Result<&checkpoint_fs::rooted::PublicationStaging<'p, PlatformDir>, CheckpointError> {
        if self.loose_staging.is_none() {
            self.loose_staging = Some(self.publisher.root.open_publication_staging("tmp")?);
        }
        Ok(self
            .loose_staging
            .as_ref()
            .expect("loose staging was acquired"))
    }

    #[cfg(target_os = "linux")]
    fn repair_loose_object(
        &mut self,
        label: &str,
        bytes: &[u8],
        hash: ContentHash,
    ) -> Result<PublishedReceipt, CheckpointError> {
        let publisher = self.publisher;
        let receipt = publisher.publish_object(label, bytes, hash, Some(self.loose_staging()?))?;
        // A concurrent repair can win before the standalone path rechecks.
        if receipt.deduped {
            self.dedup_shards.insert(receipt.hash.shard().to_string());
        } else if !self.repair_parent_registered {
            let parent = self.loose_staging()?.hold_parent()?;
            self.send(Work::RepairParent(parent))?;
            self.repair_parent_registered = true;
        }
        self.seen.insert(receipt.hash.as_str().to_string());
        Ok(receipt)
    }

    /// The pack path of [`Self::publish_bytes`]: dedup against the pack
    /// index (verify-before-dedup = the stored bytes must EQUAL the bytes in
    /// hand, whose hash we just computed), otherwise append to the pack.
    /// A damaged packed occupant simply fails the comparison and a fresh
    /// good copy goes into this batch's pack; readers prefer any copy that
    /// verifies. A loose occupant is not consulted: a duplicate in a pack
    /// costs bytes, never correctness, and the lookup would cost a syscall
    /// walk per new object.
    fn publish_packed(
        &mut self,
        hash: ContentHash,
        raw: RawHash,
        bytes: &[u8],
    ) -> Result<PublishedReceipt, CheckpointError> {
        let size = bytes.len() as u64;
        let held = self.packs.as_ref().is_some_and(|set| {
            set.locations(&raw).any(|loc| {
                loc.entry.len == size
                    && set
                        .pack(&loc)
                        .read_entry(&loc.entry)
                        .is_ok_and(|stored| stored == bytes)
            })
        });
        if held {
            self.dedup_pack_dir = true;
            self.seen.insert(hash.as_str().to_string());
            return Ok(PublishedReceipt {
                hash,
                size,
                deduped: true,
                repaired: None,
            });
        }
        if let Some(full) = self.packer.append(&raw, bytes, self.written_at_ms)? {
            self.send(Work::Pack(full))?;
        }
        self.seen.insert(hash.as_str().to_string());
        Ok(PublishedReceipt {
            hash,
            size,
            deduped: false,
            repaired: None,
        })
    }

    /// Queue work for the worker (blocks while the worker is busy and one
    /// unit is already queued: bounded open files).
    fn send(&mut self, work: Work<'p>) -> Result<(), CheckpointError> {
        if self.to_worker.send(work).is_err() {
            // The worker only ends early by panicking (this side still owns
            // the sender), and `with_batch` re-raises that panic at join.
            // A recorded failure, if any, is the more useful answer now.
            if let Some(error) = take_failure(&self.failure) {
                return Err(error);
            }
        }
        Ok(())
    }

    /// Queue the filling chunk of loose objects.
    fn hand_off(&mut self) -> Result<(), CheckpointError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::take(&mut self.pending);
        self.send(Work::Loose(chunk))
    }

    /// Queue the directories of every object this batch relied on without
    /// writing, for the end-of-batch fsync.
    fn hand_off_dedup(&mut self) -> Result<(), CheckpointError> {
        if self.dedup_shards.is_empty() && !self.dedup_pack_dir {
            return Ok(());
        }
        let shards = std::mem::take(&mut self.dedup_shards);
        let pack_dir = std::mem::take(&mut self.dedup_pack_dir);
        self.send(Work::Dedup { shards, pack_dir })
    }

    /// Finish the open pack, if any, and queue it.
    fn hand_off_pack(&mut self) -> Result<(), CheckpointError> {
        match self.packer.finish()? {
            Some(pack) => self.send(Work::Pack(pack)),
            None => Ok(()),
        }
    }
}
