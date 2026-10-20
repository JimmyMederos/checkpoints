//! checkpoint-cas — bounded read-only access to the content-addressed object
//! store, with rehash-on-read.
//!
//! Byte-exact port of the read side of `BlobStore` in the frozen JS engine
//! (`packages/checkpoint-engine/src/cas.mjs`, tree
//! `9005218a7c0f6a4964bfa07389c97477eaab1f42`) per
//! `rust-campaign/INTERFACES.md`. Lane E owns this crate. std-only; hashing
//! comes from `checkpoint-format::sha256_hex`.
//!
//! # Read-only scope: the quarantine divergence (conductor-pinned)
//!
//! The JS `BlobStore.readBytes` QUARANTINES a corrupt blob (a best-effort
//! rename to `quarantine/<hash>.<actual[0..8]>.bin`, `src/cas.mjs:146-159`) —
//! a mutation. This crate is the read-only nucleus: it NEVER mutates the
//! store. A hash mismatch is reported as `cas/corrupt-object` with detail
//! `{hash, actual, quarantined: null}` (the same shape the JS produces when
//! its best-effort quarantine fails) and the bytes are left in place. Two
//! observable consequences, both deliberate:
//!
//! - A second read of a corrupt hash reports `cas/corrupt-object` again,
//!   where the JS reports `cas/missing-object` (its first read moved the
//!   bytes to `quarantine/`).
//! - The error message says `not quarantined (read-only nucleus)` where the
//!   JS says `quarantined`. The `code` and `detail` are byte-exact; the
//!   message is not, because claiming a quarantine that did not happen would
//!   be a lie. Codes are what callers and the corpus match on.
//!
//! The QUARANTINE ITSELF now lives on the WRITE side, not here: when
//! `checkpoint_store::Publisher::publish_bytes` meets a corrupt object at an
//! address whose correct bytes the caller holds, it moves the damaged bytes
//! to `quarantine/<hash>.<actual[0..8]>.bin` (never deleting them),
//! republishes the verified bytes, and reports
//! `repaired: {quarantined: <path>}` on its receipt (see that module's
//! "Corrupt-object repair"). READERS are unchanged by that: a corrupt object
//! still refuses `cas/corrupt-object` here and nothing is moved by a read.
//!
//! # Root containment and symlinks (fail closed)
//!
//! Every path is derived from `checkpoint-format::layout` and the validated
//! `ContentHash` (`^[0-9a-f]{64}$`), so `..` is impossible by construction.
//! The object file is inspected with `symlink_metadata` and a symlinked
//! object file is reported as UNREADABLE rather than read through. The JS is
//! silent on this: `stat`/`open` follow symlinks, so the JS would happily
//! serve bytes through a symlinked object file. With no JS law to port, this
//! crate fails closed (a symlink inside `objects/` is never produced by the
//! engine's own write path) and notes it here. Residual gap, also noted:
//! intermediate components (`objects/`, `objects/<hh>/`) are resolved by the
//! OS exactly as the JS resolves them — a symlink there is followed. Only
//! the final object-file component is pinned no-follow.
//!
//! # Bounded reads
//!
//! [`BlobReader::read_bytes`] / [`BlobReader::read_all`] refuse any object
//! over [`MAX_READ_BYTES`] (= `MAX_CAPTURE_FILE_BYTES`, 256 MiB,
//! `rust-campaign/archaeology/laws.md` bounds #1 — no legitimate store can
//! contain a larger blob, because capture refuses such files by name) with
//! the typed refusal `cas/object-too-large` instead of OOMing. The cap is
//! checked on the metadata size before reading AND enforced while reading
//! (the read is capped at `MAX_READ_BYTES + 1`), so a file that grows
//! between inspection and open is still bounded. `has`/`size` do not apply
//! the cap: presence and length are facts, not reads.
//!
//! # Three separate facts in the error surface
//!
//! - missing (ENOENT anywhere at the object path): `has` answers `false`;
//!   `size`/`read_bytes` refuse `cas/missing-object` (exact JS message
//!   `object <hash> is not in this store`, detail `{hash}`).
//! - corrupt (rehash mismatch): integrity error `cas/corrupt-object`,
//!   detail `{hash, actual, quarantined: null}`; never served.
//! - unreadable (any other I/O error, or a symlinked object file): the Rust
//!   error `cas/object-unreadable`, NEVER collapsed into absent. The JS
//!   propagates the raw OS error here (`src/cas.mjs:129-131`, `has()` at
//!   `:80-81`) whose `.code` is the Node errno spelling (`"EACCES"`, …) and
//!   cannot-tell surfaces read exactly that from `detail.code` — so the
//!   detail carries `code` via [`os_code()`], plus `io_kind` (the
//!   `std::io::ErrorKind` debug name, or `"Symlink"`) and `cause` (the OS
//!   message or the symlink explanation) as diagnostics.
//!
//! # Rust-only codes (the JS throws a raw OS error or is silent in these
//! cases; every JS-issued code — `cas/bad-hash`, `cas/missing-object`,
//! `cas/corrupt-object`, `cas/bad-descriptor` — is byte-exact)
//!
//! - `cas/object-unreadable` — unreadable/symlinked object (JS: raw error).
//! - `cas/object-too-large` — the read cap above (JS: no CAS-side cap).
//!
//! `size()` itself is a Rust addition: the JS `BlobStore` has no such
//! method. It follows the same ENOENT/unreadable discipline as `read_bytes`.
//!
//! # Descriptor hash coercion
//!
//! `read_all` validates `kind` exactly like the JS (`descriptor?.kind !==
//! "whole"` → `cas/bad-descriptor`, detail `{descriptor}`). The `hash` then
//! goes through the JS `pathFor` regex gate: a string becomes a
//! `ContentHash` (`cas/bad-hash`, byte-exact); a non-string reproduces the
//! JS `String()` coercion for the refusal message (`null`/`true`/`1`/
//! `[object Object]`, array elements joined with `,`). A MISSING `hash` key
//! is `undefined` in JS; the message says `undefined` to match, while the
//! detail carries `null` — `JsonValue` cannot represent `undefined`.

#![forbid(unsafe_code)]

use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::Arc;

use checkpoint_format::error::{integrity_error, refusal};
use checkpoint_format::{
    os_code, sha256_hex, CheckpointError, ContentHash, JsonObject, JsonValue, StorePaths,
};

/// The CAS read cap: `MAX_CAPTURE_FILE_BYTES` (256 MiB), the size at which
/// the JS FILES lane refuses a file by name. No legitimate store holds a
/// larger blob; anything bigger is refused rather than read into memory.
pub const MAX_READ_BYTES: u64 = 256 * 1024 * 1024;

/// Read-only access to the object store of a store layout.
///
/// Constructed from the `Layout` (`checkpoint-format`'s [`StorePaths`], as
/// returned by `checkpoint_format::layout`); only `objects_dir` is used —
/// `quarantine_dir` is retained for layout parity but never touched, because
/// this crate never mutates the store (see crate docs; quarantining happens
/// in the store crate's repair-on-publish path, never on a read).
///
/// The pinned public surface (lane F builds against it): [`BlobReader::new`],
/// [`BlobReader::read_bytes`], [`BlobReader::has`], [`BlobReader::size`],
/// [`BlobReader::read_all`].
#[derive(Clone)]
pub struct BlobReader {
    paths: StorePaths,
    authority: Option<Arc<checkpoint_fs::PlatformRootedDir>>,
}

impl std::fmt::Debug for BlobReader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BlobReader")
            .field("paths", &self.paths)
            .field("authority_bound", &self.authority.is_some())
            .finish()
    }
}

impl BlobReader {
    pub fn new(paths: &StorePaths) -> BlobReader {
        BlobReader {
            paths: paths.clone(),
            authority: None,
        }
    }

    /// Construct a reader bound to an already-opened store authority.
    pub fn from_authority(
        paths: &StorePaths,
        authority: &checkpoint_fs::PlatformRootedDir,
    ) -> Result<BlobReader, CheckpointError> {
        authority.assert_path_binding(&paths.root)?;
        Ok(BlobReader {
            paths: paths.clone(),
            authority: Some(Arc::new(authority.try_clone()?)),
        })
    }

    fn rel_for(&self, hash: &ContentHash) -> String {
        format!("objects/{}/{}", hash.shard(), hash.as_str())
    }

    /// `objects/<hh>/<hash>` — the JS `pathFor` (`src/cas.mjs:51-56`). The
    /// shard is 2 hex chars of a validated hash, so the join cannot escape
    /// the root.
    pub fn path_for(&self, hash: &ContentHash) -> PathBuf {
        self.paths
            .objects_dir
            .join(hash.shard())
            .join(hash.as_str())
    }

    /// Inspect the object file WITHOUT following a final-component symlink.
    /// `Ok(None)` is absent (ENOENT) — an answer; `Err` is unreadable —
    /// cannot-tell, never collapsed into absent.
    fn object_metadata(&self, hash: &ContentHash) -> Result<Option<Metadata>, CheckpointError> {
        match fs::symlink_metadata(self.path_for(hash)) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    Err(unreadable(
                        hash,
                        "UNKNOWN",
                        "Symlink",
                        "object path is a symlink; the read-only nucleus refuses to follow it",
                    ))
                } else {
                    Ok(Some(metadata))
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(unreadable_io(hash, &error)),
        }
    }

    /// Read a blob, ALWAYS re-hashing the stored bytes and comparing against
    /// the address they were filed under (`src/cas.mjs:134`). A mismatch is
    /// `cas/corrupt-object` and the bytes are NEVER served. Unlike the JS,
    /// the corrupt object is left in place (read-only nucleus; see crate
    /// docs).
    pub fn read_bytes(&self, hash: &ContentHash) -> Result<Vec<u8>, CheckpointError> {
        if let Some(authority) = &self.authority {
            let bytes = authority
                .read_file_bounded(
                    &self.rel_for(hash),
                    checkpoint_fs::ByteBudget::custom("cas-object", MAX_READ_BYTES),
                )?
                .ok_or_else(|| missing(hash))?;
            let actual = sha256_hex(&bytes);
            if actual != hash.as_str() {
                return Err(integrity_error(
                    "cas/corrupt-object",
                    format!(
                        "object {hash} failed verification (bytes hash to {actual}); not quarantined (read-only nucleus)"
                    ),
                    JsonObject::from([
                        ("hash", JsonValue::from(hash.as_str())),
                        ("actual", JsonValue::from(actual)),
                        ("quarantined", JsonValue::Null),
                    ]),
                ));
            }
            return Ok(bytes);
        }
        let metadata = match self.object_metadata(hash)? {
            Some(metadata) => metadata,
            None => return Err(missing(hash)),
        };
        if metadata.len() > MAX_READ_BYTES {
            return Err(too_large(hash, metadata.len()));
        }
        let file = File::open(self.path_for(hash)).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                // Removed between inspection and open: reads as missing, as
                // the JS `open()` ENOENT does (`src/cas.mjs:128-130`).
                missing(hash)
            } else {
                unreadable_io(hash, &error)
            }
        })?;
        // Bounded even if the file grew between metadata and open.
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(MAX_READ_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| unreadable_io(hash, &error))?;
        if bytes.len() as u64 > MAX_READ_BYTES {
            return Err(too_large(hash, bytes.len() as u64));
        }
        let actual = sha256_hex(&bytes);
        if actual != hash.as_str() {
            return Err(integrity_error(
                "cas/corrupt-object",
                format!(
                    "object {hash} failed verification (bytes hash to {actual}); not quarantined (read-only nucleus)"
                ),
                JsonObject::from([
                    ("hash", JsonValue::from(hash.as_str())),
                    ("actual", JsonValue::from(actual)),
                    ("quarantined", JsonValue::Null),
                ]),
            ));
        }
        Ok(bytes)
    }

    /// Presence check (`src/cas.mjs:58-83`): ENOENT is the recognized
    /// absence (`Ok(false)`); anything else propagates as unreadable.
    pub fn has(&self, hash: &ContentHash) -> Result<bool, CheckpointError> {
        if let Some(authority) = &self.authority {
            return match authority.metadata(&self.rel_for(hash))? {
                None => Ok(false),
                Some(metadata) if metadata.kind == checkpoint_fs::EntryKind::File => Ok(true),
                Some(metadata) => Err(checkpoint_fs::error::type_mismatch(
                    &self.rel_for(hash),
                    "regular file",
                    metadata.kind.describe(),
                )),
            };
        }
        Ok(self.object_metadata(hash)?.is_some())
    }

    /// Byte length of the stored object. Rust addition (the JS `BlobStore`
    /// has no `size`); same discipline as the read path: ENOENT refuses
    /// `cas/missing-object`, anything else unreadable is `Err`, never
    /// coerced to 0.
    pub fn size(&self, hash: &ContentHash) -> Result<u64, CheckpointError> {
        if let Some(authority) = &self.authority {
            return match authority.metadata(&self.rel_for(hash))? {
                None => Err(missing(hash)),
                Some(metadata) if metadata.kind == checkpoint_fs::EntryKind::File => {
                    Ok(metadata.len)
                }
                Some(metadata) => Err(checkpoint_fs::error::type_mismatch(
                    &self.rel_for(hash),
                    "regular file",
                    metadata.kind.describe(),
                )),
            };
        }
        match self.object_metadata(hash)? {
            Some(metadata) => Ok(metadata.len()),
            None => Err(missing(hash)),
        }
    }

    /// Read the whole content of a descriptor (`src/cas.mjs:172-184`).
    /// `{kind: "whole", hash}` is the ONLY legal shape; anything else is
    /// refused BY NAME with `cas/bad-descriptor` (the exact JS message and
    /// `{descriptor}` detail).
    pub fn read_all(&self, descriptor: &JsonValue) -> Result<Vec<u8>, CheckpointError> {
        let object = descriptor.as_object();
        let kind = object
            .and_then(|object| object.get("kind"))
            .and_then(JsonValue::as_str);
        if kind != Some("whole") {
            return Err(refusal(
                "cas/bad-descriptor",
                "content descriptor must be whole",
                JsonObject::from([("descriptor", descriptor.clone())]),
            ));
        }
        let hash_value = object.and_then(|object| object.get("hash"));
        let hash = match hash_value {
            Some(JsonValue::Str(value)) => ContentHash::new(value.clone())?,
            other => return Err(coerced_bad_hash(other)),
        };
        self.read_bytes(&hash)
    }
}

/// `cas/missing-object` — the exact JS refusal (`src/cas.mjs:129`).
fn missing(hash: &ContentHash) -> CheckpointError {
    refusal(
        "cas/missing-object",
        format!("object {hash} is not in this store"),
        JsonObject::from([("hash", JsonValue::from(hash.as_str()))]),
    )
}

/// `cas/object-unreadable` (Rust-only) for a raw I/O error the JS would
/// have propagated untyped. `detail.code` carries the Node errno spelling
/// (`checkpoint_format::os_code`) — the bytes cannot-tell surfaces read.
fn unreadable_io(hash: &ContentHash, error: &io::Error) -> CheckpointError {
    unreadable(
        hash,
        os_code(error),
        &format!("{:?}", error.kind()),
        error.to_string(),
    )
}

/// `cas/object-unreadable` (Rust-only): the object exists but cannot be
/// read through — cannot-tell, never absent. `code` is the Node errno
/// spelling (`"EACCES"`, …); the fail-closed symlink case has no errno and
/// carries `"UNKNOWN"` — itself in the pinned cannot-tell vocabulary
/// (`EPERM EACCES EBUSY EMFILE ENFILE EAGAIN EIO ETIMEDOUT EISDIR
/// UNKNOWN`), so consumers of `detail.code` always get an honest
/// in-vocabulary answer. `io_kind` is the `std::io::ErrorKind` debug name
/// (or `"Symlink"`), kept as extra diagnostic.
fn unreadable(
    hash: &ContentHash,
    code: impl Into<String>,
    io_kind: &str,
    cause: impl Into<String>,
) -> CheckpointError {
    let cause = cause.into();
    refusal(
        "cas/object-unreadable",
        format!("object {hash} is unreadable: {cause}"),
        JsonObject::from([
            ("hash", JsonValue::from(hash.as_str())),
            ("code", JsonValue::from(code.into())),
            ("io_kind", JsonValue::from(io_kind)),
            ("cause", JsonValue::from(cause)),
        ]),
    )
}

/// `cas/object-too-large` (Rust-only): over the read cap, refused rather
/// than read into memory.
fn too_large(hash: &ContentHash, size: u64) -> CheckpointError {
    refusal(
        "cas/object-too-large",
        format!("object {hash} is {size} bytes, over the {MAX_READ_BYTES}-byte read cap"),
        JsonObject::from([
            ("hash", JsonValue::from(hash.as_str())),
            ("size", JsonValue::Int(clamp_i64(size))),
            ("limit", JsonValue::Int(MAX_READ_BYTES as i64)),
        ]),
    )
}

/// `cas/bad-hash` for a descriptor `hash` that is not a string, mirroring
/// the JS regex gate after `String()` coercion (`src/cas.mjs:52-54`).
fn coerced_bad_hash(value: Option<&JsonValue>) -> CheckpointError {
    refusal(
        "cas/bad-hash",
        format!(
            "not a sha256 hex address: {}",
            checkpoint_format::js_string_or_undefined(value)
        ),
        JsonObject::from([(
            "hash",
            // `undefined` (absent key) is unrepresentable in JsonValue;
            // surfaced as null. See crate docs.
            value.cloned().unwrap_or(JsonValue::Null),
        )]),
    )
}

/// Sizes above i64::MAX cannot be a JsonValue::Int; clamp for the detail.
fn clamp_i64(size: u64) -> i64 {
    i64::try_from(size).unwrap_or(i64::MAX)
}
