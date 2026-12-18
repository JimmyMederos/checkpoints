//! Stable per-file capture.
//!
//! A naive capture opens the file, checks the size ONCE, and reads whatever
//! is there by the time the read lands — then publishes the WALK-time `size`
//! beside bytes read later. A file that changes between walk and read (or
//! while being read) would ship a manifest entry whose size and hash
//! describe DIFFERENT content, and nothing would detect it.
//!
//! We must not publish inconsistent size/hash metadata, so each file goes
//! through a bounded stability protocol:
//!
//! 1. open through the rooted authority ([`checkpoint_fs::RootedDir`],
//!    no-follow on every component);
//! 2. INSPECT the fresh handle: type + identity + size;
//! 3. enforce the 256 MiB cap against THIS observation — a guard that can
//!    be outrun by an ordinary `cp` is not a guard;
//! 4. stream-hash the bytes under the ceiling;
//! 5. RE-INSPECT THE SAME HANDLE: identity unchanged, type unchanged,
//!    final size == bytes actually hashed, and the full stat tuple
//!    (mtime, ctime, mode, ...) unchanged (H131);
//! 6. any divergence → retry, up to [`MAX_STABILITY_ATTEMPTS`] attempts;
//! 7. still changing → refuse `files/changed-during-capture`, naming the
//!    path.
//!
//! The recorded size is the length ACTUALLY HASHED — never a stat, never a
//! walk-time belief.
//!
//! # The precise promise
//!
//! FILES capture publishes internally consistent entries: size equals the
//! number of bytes hashed, hash equals those bytes, observed through one
//! handle with identity+length+stat-tuple stability checks and bounded
//! retry. It does NOT claim a point-in-time snapshot of
//! concurrently-modified files.
//!
//! The promise is INTERNAL CONSISTENCY plus detected-change refusal —
//! deliberately weaker than an atomic single-instant snapshot.
//!
//! # Adversarial window analysis — what a published entry means
//!
//! (a) Change BETWEEN walk-lstat and open. Nothing walk-time survives into
//!     the entry except the path STRING: [`checkpoint_fs::RootedDir::
//!     open_regular_file`] lstats, opens no-follow on every component, and
//!     fstats the very handle it returns (closing the check-to-use window,
//!     C3/C4/A3). Whatever the path names at open time is what gets
//!     inspected, hashed, and described; a swap to a symlink/special file in
//!     this window is a typed type-mismatch refusal. CONSISTENT: the entry
//!     describes, completely and only, the content the handle produced.
//!
//! (b) Same-length in-place modification DURING hashing (same dev, inode,
//!     and length). DETECTED in the common case (H131): a `write` moves the
//!     inode's mtime and ctime, so the full stat tuple taken at observation
//!     2 differs from observation 1 and the round is discarded and retried
//!     like (d). Without that check a rewrite landing part-way through the
//!     read published a mix of old and new bytes that never existed on disk
//!     together. RESIDUAL, undetected: a write that leaves the tuple
//!     unchanged — one landing inside the same timestamp tick as
//!     observation 1 on a filesystem with coarse timestamps, or a store
//!     through a shared writable mapping, which does not update the
//!     timestamps until writeback (H99). For those the entry claims only
//!     "hash H of the N bytes this handle produced in one round". Closing
//!     the residual needs a second full read (double-hash equality) — 2x
//!     I/O on EVERY capture — a cost the default does not pay.
//!     Pinned by the hostile test suite (see tests/capture_lane/stability.rs).
//!
//! (c) Change AFTER close / BEFORE publish (blob write, envelope mint).
//!     OUT OF SCOPE by construction: once [`CapturedFile`] exists, the bytes
//!     are durably ours via the sink; later mutation of the SOURCE cannot
//!     corrupt or invalidate the published pair. Proven by test.
//!
//! (d) Growth/shrink DURING read. DETECTED: growth past the ceiling marks
//!     the round unstable mid-read; observation 2 requires the final fstat
//!     length to equal the bytes actually hashed; any divergence discards
//!     the round, retries within [`MAX_STABILITY_ATTEMPTS`], then refuses
//!     `files/changed-during-capture` with nothing published.
//!
//! # Scope note on identity (precision over the reviewer finding)
//!
//! Both observations run `fstat` on ONE held descriptor: dev, inode, and
//! type of that descriptor CANNOT change between them, so the stamp equality
//! at observation 2 is one-inode PROVENANCE documentation whose operative
//! content is LENGTH agreement (`total == stamp.len`) and the full stat
//! tuple (H131). A path-level rename/replace AFTER open is outside this
//! handle-scoped protocol ("inspect the same handle again"): it is caught
//! for certain only when it lands before/during open (window (a)). On Linux
//! replacing the name usually moves the held inode's ctime too (its link
//! count drops), so such a round is retried, but nothing promises that. A
//! cheap post-hash lstat-by-path identity cross-check would close this
//! residual window; it is not implemented (see the options below).

//! # Strengthenings considered, none implemented
//!
//! 1. Second-pass hash equality (re-open + re-hash, compare digests).
//!    Closes window (b) entirely. Cost: 2x read I/O and hashing on EVERY
//!    file of every capture (and doubles the ceiling race surface).
//!    VERDICT: the only complete fix for (b); not implemented because it
//!    doubles the I/O of every capture. Could be an opt-in capture mode.
//! 2. Post-hash path lstat cross-check (`root.metadata(rel)` dev/ino vs the
//!    held handle's stamp). Closes the rename/replace-after-open residual
//!    named in the scope note. Cost: ONE stat per file (~negligible; no
//!    extra byte I/O). Caveats: still TOCTOU (swap can land after the
//!    check), win32 has no POSIX inode (length-only there anyway). Changes
//!    observable behavior (new refusal class on live-rename workloads), so
//!    it is not implemented. Best cost/benefit IF a typed refusal is
//!    acceptable.
//! 3. mtime/btime as evidence of SAMENESS. REJECTED: mtime is coarse
//!    (1s–100ns granular depending on fs), settable by any writer
//!    (utimensat), and btime is not portably observable, so an unchanged
//!    tuple never lets a round skip reading or checks. The tuple is used
//!    only the other way (H131): a CHANGED tuple across one round proves a
//!    change and forces a retry. That can only discard rounds, never accept
//!    one the length check would have refused.
//! 4. fstat-after-close. REDUNDANT/impossible: observation 2 already fstats
//!    before drop; after close the descriptor is gone. Adds nothing.

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, ErrorKind, JsonObject, JsonValue};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::RootedDir;

use crate::ignore::IGNORE_FILE;
use crate::payload::CaptureSink;
use crate::stat_cache::{Learned, StatStamp};

/// The largest file this lane will read into memory: 256 MiB. It bounds ONE
/// file's allocation, it is a FILES-lane
/// cap and NEVER a global CAS cap, and tests pin the CONSTANT as well as
/// the behavior.
pub const MAX_CAPTURE_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Total observation rounds before refusal (retry a bounded number of
/// times (3), then refuse). Attempt 3 is the
/// last chance; a fourth instability never happens because the capture has
/// already refused.
pub const MAX_STABILITY_ATTEMPTS: u32 = 3;

/// The remedy every FILES read refusal names.
const REMEDY: &str = IGNORE_FILE;

/// Test seam for the stability protocol: hooks called at the two points a
/// racing writer could act between observations. Production passes `()`.
///
/// - [`Self::on_observed`] runs after the fresh-handle inspection, before a
///   byte is hashed;
/// - [`Self::on_hashed`] runs after hashing completes, before the SAME
///   handle is re-inspected.
pub trait RaceProbe {
    fn on_observed(&self, _rel: &str) {}
    fn on_hashed(&self, _rel: &str) {}
}

impl RaceProbe for () {}

/// One stably captured file: the hash of exactly the bytes handed to the
/// sink, and the count of those bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedFile {
    pub size: u64,
    pub hash: String,
}

/// One stably read file kept in memory, not yet handed to any sink: the
/// parallel capture's unit of work. `hash` is the sha256 hex of `bytes`
/// computed while reading; `learned` is the stat-cache row this read earned
/// (present only when the handle's full stat tuple was identical before and
/// after the read).
#[derive(Debug)]
pub struct BufferedFile {
    pub bytes: Vec<u8>,
    pub hash: String,
    pub learned: Option<Learned>,
}

/// What the two handle observations must agree on. dev+ino on Unix (the
/// [`checkpoint_fs::HandleIdentity`] vocabulary); on Windows only the length
/// participates — win32 cannot observe a POSIX-style inode through std, so
/// the protocol degrades to length agreement there rather than inventing an
/// identity (documented divergence; the hostile suite runs on Linux).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    len: u64,
}

fn stamp_of(meta: &std::fs::Metadata) -> FileStamp {
    FileStamp {
        #[cfg(unix)]
        device: std::os::unix::fs::MetadataExt::dev(meta),
        #[cfg(unix)]
        inode: std::os::unix::fs::MetadataExt::ino(meta),
        len: meta.len(),
    }
}

/// Read one file for capture under the stability protocol. On success the
/// complete content was handed to `sink` EXACTLY ONCE and its sha256 hex is
/// returned beside the byte count.
pub fn read_for_capture<D, S, P>(
    root: &RootedDir<D>,
    rel: &str,
    sink: &mut S,
    max_bytes: u64,
    probe: &P,
) -> Result<CapturedFile, CheckpointError>
where
    D: DirHandle,
    S: CaptureSink,
    P: RaceProbe,
{
    let stable = read_stable(root, rel, max_bytes, probe, false, &mut |_| true)?
        .expect("an unbudgeted read cannot be cancelled");
    // Publish exactly once, only after both observations agree:
    // inconsistent size/hash metadata can never leave this module.
    let size = stable.bytes.len() as u64;
    let hash = sink.blob(&stable.bytes)?;
    Ok(CapturedFile { size, hash })
}

/// The stability protocol without the sink: stably read one file into
/// memory, hashing as it streams. Same attempts, same refusals as
/// [`read_for_capture`]; safe to call from many threads at once.
pub fn read_buffered<D, P>(
    root: &RootedDir<D>,
    rel: &str,
    max_bytes: u64,
    probe: &P,
) -> Result<BufferedFile, CheckpointError>
where
    D: DirHandle,
    P: RaceProbe,
{
    Ok(
        read_stable(root, rel, max_bytes, probe, true, &mut |_| true)?
            .expect("an unbudgeted read cannot be cancelled"),
    )
}

/// The same read with a pipeline-owned capacity reservation. `None` means
/// cancellation while waiting for capacity; it never becomes a file refusal.
pub(crate) fn read_buffered_reserved<D, P>(
    root: &RootedDir<D>,
    rel: &str,
    max_bytes: u64,
    probe: &P,
    reservation: &mut crate::pipeline::BufferReservation<'_>,
) -> Result<Option<BufferedFile>, CheckpointError>
where
    D: DirHandle,
    P: RaceProbe,
{
    read_stable(root, rel, max_bytes, probe, true, &mut |bytes| {
        reservation.reserve(bytes)
    })
}

fn read_stable<D, P>(
    root: &RootedDir<D>,
    rel: &str,
    max_bytes: u64,
    probe: &P,
    want_hash: bool,
    reserve: &mut impl FnMut(u64) -> bool,
) -> Result<Option<BufferedFile>, CheckpointError>
where
    D: DirHandle,
    P: RaceProbe,
{
    use checkpoint_format::Sha256;
    for _attempt in 1..=MAX_STABILITY_ATTEMPTS {
        // Open through rooted authority; every raw open failure becomes the
        // typed unreadable-file refusal naming path + errno + remedy
        // — absence included: a vanished file refuses the same way with
        // ENOENT.
        let mut file = match root.open_regular_file(rel) {
            Ok(Some(file)) => file,
            Ok(None) => return Err(unreadable_file(rel, "ENOENT", "the file does not exist")),
            Err(e) if e.kind == ErrorKind::Io => {
                let cause = e.message.clone();
                return Err(unreadable_file(rel, e.code, cause));
            }
            // fs/type-mismatch, forbidden identities, invalid paths:
            // already typed, propagate unchanged.
            Err(e) => return Err(e),
        };

        let read_at = crate::stat_cache::now_ns();
        probe.on_observed(rel);

        // Observation 1: the handle we are about to read (C4 — never a
        // stale walk belief).
        let first = file.metadata().map_err(|e| {
            let typed = CheckpointError::io(e, format!("cannot fstat {rel:?}"), JsonObject::new());
            let cause = typed.message.clone();
            unreadable_file(rel, typed.code, cause)
        })?;
        if !first.is_file() {
            return Err(checkpoint_fs::error::type_mismatch(
                rel,
                "regular file",
                "special file",
            ));
        }
        let stamp = stamp_of(&first);
        if stamp.len > max_bytes {
            // Checked against the FRESH handle stat BEFORE a single byte is
            // read: a sparse oversized file never
            // allocates or reads its nominal size.
            return Err(file_too_large(rel, stamp.len, max_bytes));
        }

        // Reserve the fresh handle's COMPLETE capacity before allocation.
        // Never grow this Vec: an unstable attempt is dropped before the
        // next reservation, avoiding unaccounted realloc/copy overlap.
        if !reserve(stamp.len) {
            return Ok(None);
        }
        let allocation_failure = |cause: String| {
            refusal(
                "files/buffer-allocation",
                format!(
                    "cannot allocate a {}-byte capture buffer for {rel}: {cause}",
                    stamp.len
                ),
                JsonObject::from([
                    ("path", JsonValue::from(rel)),
                    (
                        "size",
                        JsonValue::from(i64::try_from(stamp.len).unwrap_or(i64::MAX)),
                    ),
                ]),
            )
        };
        let capacity =
            usize::try_from(stamp.len).map_err(|err| allocation_failure(err.to_string()))?;
        let mut buffer = Vec::new();
        buffer
            .try_reserve_exact(capacity)
            .map_err(|err| allocation_failure(err.to_string()))?;
        if buffer.capacity() != capacity {
            // reserve_exact may report more capacity on another allocator.
            // Never retain/read an allocation larger than its reservation.
            let observed = buffer.capacity();
            drop(buffer);
            reserve(0);
            return Err(allocation_failure(format!(
                "allocator returned {observed} bytes of capacity for {capacity} reserved bytes"
            )));
        }

        // Stream-hash into that fixed capacity. A chunk past the observed
        // size proves growth; do not append it, even if below max_bytes.
        // Retrying from a new handle retains the existing stability policy.
        const CHUNK: usize = 64 * 1024;
        let mut chunk = [0u8; CHUNK];
        let mut total: u64 = 0;
        let mut hasher = want_hash.then(Sha256::new);
        loop {
            use std::io::Read;
            let n = file.read(&mut chunk).map_err(|e| {
                let typed =
                    CheckpointError::io(e, format!("cannot read {rel:?}"), JsonObject::new());
                let cause = typed.message.clone();
                unreadable_file(rel, typed.code, cause)
            })?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > stamp.len {
                break;
            }
            if let Some(hasher) = hasher.as_mut() {
                hasher.update(&chunk[..n]);
            }
            buffer.extend_from_slice(&chunk[..n]);
        }
        let stable_round = total <= max_bytes;

        probe.on_hashed(rel);

        // Observation 2: THE SAME HANDLE. Final length != bytes hashed →
        // the round lied and we retry from a fresh open. The identity/type
        // halves of the stamp comparison are PROVENANCE documentation: dev/
        // ino/type of one held descriptor cannot change between two fstats.
        // The operative content is the LENGTH agreement and the FULL stat
        // tuple (H131): a same-length rewrite in place during the read
        // moves mtime/ctime, and without that check the round would publish
        // bytes from before and after the write mixed together. See the
        // module scope note for what this means for post-open renames.
        let first_tuple = StatStamp::of(&first);
        let second_ok = stable_round
            && match file.metadata() {
                Ok(second) => {
                    second.is_file()
                        && stamp_of(&second) == stamp
                        && total == stamp.len
                        && StatStamp::of(&second) == first_tuple
                }
                Err(_) => false,
            };
        drop(file);

        if second_ok {
            // Both observations agree on the full tuple, so the round earns
            // its stat-cache row too.
            let hash = hasher
                .map(|h| {
                    const DIGITS: &[u8; 16] = b"0123456789abcdef";
                    let mut hex = String::with_capacity(64);
                    for byte in h.finalize() {
                        hex.push(DIGITS[usize::from(byte >> 4)] as char);
                        hex.push(DIGITS[usize::from(byte & 15)] as char);
                    }
                    hex
                })
                .unwrap_or_default();
            let learned = match first_tuple {
                Some(tuple) if want_hash => Learned::new(tuple, read_at, &hash),
                _ => None,
            };
            return Ok(Some(BufferedFile {
                bytes: buffer,
                hash,
                learned,
            }));
        }
        drop(buffer);
        if !reserve(0) {
            return Ok(None);
        }
    }
    Err(refusal(
        "files/changed-during-capture",
        format!(
            "{rel} kept changing while it was being captured ({MAX_STABILITY_ATTEMPTS} \
             attempts); recording it anyway would publish a manifest entry whose size and \
             hash describe different content — quiesce the writer and try again"
        ),
        JsonObject::from([
            ("path", JsonValue::from(rel)),
            ("attempts", JsonValue::from(MAX_STABILITY_ATTEMPTS as i64)),
        ]),
    ))
}

fn unreadable_file(path: &str, code: &'static str, cause: impl Into<String>) -> CheckpointError {
    let cause = cause.into();
    refusal(
        "files/unreadable-file",
        format!(
            "cannot read {path} ({code}); a capture must read every file it records, so it \
             refuses rather than recording an entry it never read — exclude that path in \
             {REMEDY} if it does not belong in the checkpoint, or make it readable"
        ),
        JsonObject::from([
            ("path", JsonValue::from(path)),
            ("code", JsonValue::from(code)),
            ("remedy", JsonValue::from(REMEDY)),
            ("cause", JsonValue::from(cause)),
        ]),
    )
}

fn file_too_large(path: &str, size: u64, limit: u64) -> CheckpointError {
    refusal(
        "files/file-too-large",
        format!(
            "{path} is {size} bytes, over this lane's {limit}-byte capture limit; capture \
             reads a file whole, so this would be an out-of-memory kill mid-capture — \
             exclude it in {REMEDY} if it does not belong in the checkpoint"
        ),
        JsonObject::from([
            ("path", JsonValue::from(path)),
            (
                "size",
                JsonValue::from(i64::try_from(size).unwrap_or(i64::MAX)),
            ),
            (
                "limit",
                JsonValue::from(i64::try_from(limit).unwrap_or(i64::MAX)),
            ),
            ("remedy", JsonValue::from(REMEDY)),
        ]),
    )
}

#[cfg(all(test, target_os = "linux"))]
mod buffer_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn retry_releases_the_old_capacity_before_reserving_the_new_observation() {
        std::fs::create_dir_all(std::env::temp_dir()).unwrap();
        let path = std::env::temp_dir().join(format!("ckpt-retry-capacity-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        let _cleanup = checkpoint_testdir::TestDir::adopt(path.clone());
        let file = path.join("file");
        std::fs::write(&file, vec![0; 4096]).unwrap();
        struct Grow {
            file: std::path::PathBuf,
            once: AtomicBool,
        }
        impl RaceProbe for Grow {
            fn on_hashed(&self, _: &str) {
                if !self.once.swap(true, Ordering::SeqCst) {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(&self.file)
                        .unwrap()
                        .set_len(16384)
                        .unwrap();
                }
            }
        }
        let probe = Grow {
            file,
            once: AtomicBool::new(false),
        };
        let root = checkpoint_fs::StdRootedDir::open(&path).unwrap();
        let mut charges = Vec::new();
        let buffered = read_stable(&root, "file", 16384, &probe, true, &mut |bytes| {
            charges.push(bytes);
            true
        })
        .unwrap()
        .unwrap();
        assert_eq!(charges, [4096, 0, 16384]);
        assert_eq!(buffered.bytes.len(), 16384);
        assert_eq!(
            buffered.bytes.capacity(),
            16384,
            "no geometric growth or retained retry capacity"
        );
        assert_eq!(
            buffered.hash,
            checkpoint_format::sha256_hex(&buffered.bytes)
        );

        let mut allocation_attempted = false;
        let error = read_stable(&root, "file", 4096, &(), true, &mut |_| {
            allocation_attempted = true;
            true
        })
        .unwrap_err();
        assert_eq!(error.code, "files/file-too-large");
        assert!(
            !allocation_attempted,
            "the fresh-handle file cap precedes buffer admission"
        );
        let cancelled = read_stable(&root, "file", 16384, &(), true, &mut |_| false).unwrap();
        assert!(
            cancelled.is_none(),
            "cancellation is not a user-facing file failure"
        );
        drop(root);
        std::fs::remove_dir_all(path).unwrap();
    }
}
