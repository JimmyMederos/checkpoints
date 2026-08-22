//! THE CORE CORRECTION — stable per-file capture
//! (GATE2-INTERFACES §FILES capture pins, "stable capture is a
//! contract-compatible safety correction").
//!
//! JS `readForCapture` (`packages/checkpoint-engine/src/files-lane.mjs:407-439`)
//! opens the file, checks the size ONCE, and reads whatever is there by the
//! time `readFile` lands — then publishes the WALK-time `size` beside bytes
//! read later. A file that changes between walk and read (or while being
//! read) ships a manifest entry whose size and hash describe DIFFERENT
//! content; nothing detects it (archaeology §5).
//!
//! Rust MUST NOT publish inconsistent size/hash metadata, so each file goes
//! through a bounded stability protocol:
//!
//! 1. open through the rooted authority ([`checkpoint_fs::RootedDir`],
//!    no-follow on every component);
//! 2. INSPECT the fresh handle: type + identity + size;
//! 3. enforce the 256 MiB cap against THIS observation — a guard that can
//!    be outrun by an ordinary `cp` is not a guard (`files-lane.mjs:398-405`);
//! 4. stream-hash the bytes under the ceiling;
//! 5. RE-INSPECT THE SAME HANDLE: identity unchanged, type unchanged,
//!    final size == bytes actually hashed;
//! 6. any divergence → retry, up to [`MAX_STABILITY_ATTEMPTS`] attempts;
//! 7. still changing → refuse `files/changed-during-capture`, naming the
//!    path.
//!
//! The recorded size is the length ACTUALLY HASHED — never a stat, never a
//! walk-time belief.

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, ErrorKind, JsonObject, JsonValue};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::RootedDir;

use crate::ignore::IGNORE_FILE;
use crate::payload::CaptureSink;

/// The largest file this lane will read into memory — 256 MiB, the SHIPPED
/// LAW (`MAX_CAPTURE_FILE_BYTES = 256 * 1024 * 1024`,
/// `files-lane.mjs:60`). It bounds ONE file's allocation, it is a FILES-lane
/// cap and NEVER a global CAS cap, and the gate pins the CONSTANT as well as
/// the behavior.
pub const MAX_CAPTURE_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Total observation rounds before refusal (conductor correction pin:
/// "retry a bounded number of times (3), then refuse"). Attempt 3 is the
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
    for _attempt in 1..=MAX_STABILITY_ATTEMPTS {
        // Open through rooted authority; every raw open failure becomes the
        // typed unreadable-file refusal naming path + errno + remedy
        // (`files-lane.mjs:410-424`) — absence included, because JS's open
        // of a vanished file refuses the same way with ENOENT.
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

        probe.on_observed(rel);

        // Observation 1: the handle we are about to read (C4 — never a
        // stale walk belief, `files-lane.mjs:398-405`).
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
            // read (`files-lane.mjs:426-434`): a sparse oversized file never
            // allocates or reads its nominal size.
            return Err(file_too_large(rel, stamp.len, max_bytes));
        }

        // Stream-hash under the ceiling, chunk-wise: growth past the cap
        // mid-read is instability evidence, never silently accepted bytes.
        const CHUNK: usize = 64 * 1024;
        let mut buffer: Vec<u8> = Vec::with_capacity(stamp.len.min(CHUNK as u64) as usize);
        let mut chunk = [0u8; CHUNK];
        let mut total: u64 = 0;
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
            total += n as u64;
            buffer.extend_from_slice(&chunk[..n]);
            if total > max_bytes {
                break; // grew past the ceiling mid-read → unstable round
            }
        }
        let stable_round = total <= max_bytes;

        probe.on_hashed(rel);

        // Observation 2: THE SAME HANDLE. Identity moved (rename/replace),
        // type moved, or final length != bytes hashed → the round lied and
        // we retry from a fresh open.
        let second_ok = stable_round
            && match file.metadata() {
                Ok(second) => second.is_file() && stamp_of(&second) == stamp && total == stamp.len,
                Err(_) => false,
            };
        drop(file);

        if second_ok {
            // Publish exactly once, only after both observations agree:
            // inconsistent size/hash metadata can never leave this module.
            let hash = sink.blob(&buffer)?;
            return Ok(CapturedFile { size: total, hash });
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
