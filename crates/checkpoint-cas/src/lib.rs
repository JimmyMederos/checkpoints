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
use std::sync::{Arc, Mutex};

use checkpoint_format::error::{integrity_error, refusal};
use checkpoint_format::{
    os_code, sha256_hex, CheckpointError, ContentHash, JsonObject, JsonValue, StorePaths,
};

pub mod pack;

use pack::{pack_stem, raw_from_hex, PackFile, PackSet, RawHash, UnreadablePack, PACK_DIR};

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
    /// The store's packs, loaded lazily once and shared by clones.
    packs: Arc<Mutex<Option<Arc<PackSet>>>>,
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
            packs: Arc::default(),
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
            packs: Arc::default(),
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

    // ------------------------------------------------------------------
    // Packs (see `pack` and internal/packs/PACKS-V1.md)
    // ------------------------------------------------------------------

    /// The store's pack set, loaded once (lazily) and shared by clones of
    /// this reader. A store without `objects/pack/` yields an empty set.
    pub fn pack_set(&self) -> Result<Arc<PackSet>, CheckpointError> {
        let mut guard = self.packs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(set) = guard.as_ref() {
            return Ok(Arc::clone(set));
        }
        let set = Arc::new(self.load_pack_set(None)?);
        *guard = Some(Arc::clone(&set));
        Ok(set)
    }

    /// Re-list `objects/pack/` and load packs that appeared since; packs
    /// already loaded are reused. Replaces the cached set and returns it.
    pub fn refresh_pack_set(&self) -> Result<Arc<PackSet>, CheckpointError> {
        let mut guard = self.packs.lock().unwrap_or_else(|e| e.into_inner());
        let set = Arc::new(self.load_pack_set(guard.as_deref())?);
        *guard = Some(Arc::clone(&set));
        Ok(set)
    }

    fn load_pack_set(&self, previous: Option<&PackSet>) -> Result<PackSet, CheckpointError> {
        // (name, is a regular file)
        let mut names: Vec<(String, bool)> = Vec::new();
        if let Some(authority) = &self.authority {
            if let Some(entries) = authority.read_dir(PACK_DIR)? {
                for entry in entries {
                    names.push((
                        entry.name.to_string_lossy().into_owned(),
                        entry.kind == checkpoint_fs::EntryKind::File,
                    ));
                }
            }
        } else {
            match fs::read_dir(self.paths.objects_dir.join("pack")) {
                Ok(dir) => {
                    for entry in dir {
                        let entry = entry.map_err(|e| pack_dir_unreadable(&e))?;
                        let is_file = entry.file_type().is_ok_and(|t| t.is_file());
                        names.push((entry.file_name().to_string_lossy().into_owned(), is_file));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(pack_dir_unreadable(&error)),
            }
        }
        names.sort();
        let mut packs: Vec<Arc<PackFile>> = Vec::new();
        let mut unreadable = Vec::new();
        let mut unknown = Vec::new();
        for (file_name, is_file) in names {
            let Some(stem) = pack_stem(&file_name).map(str::to_string) else {
                unknown.push(file_name);
                continue;
            };
            if !is_file {
                unreadable.push(UnreadablePack {
                    file_name,
                    reason: "not a regular file".into(),
                });
                continue;
            }
            if let Some(known) = previous.and_then(|p| p.packs().iter().find(|k| k.name == stem)) {
                packs.push(Arc::clone(known));
                continue;
            }
            match self.open_pack(&file_name) {
                Ok(Some(file)) => match PackFile::open(stem, file) {
                    Ok(pack) => packs.push(Arc::new(pack)),
                    Err(error) => unreadable.push(UnreadablePack {
                        file_name,
                        reason: error.to_string(),
                    }),
                },
                // Merged away between the listing and the open.
                Ok(None) => {}
                Err(reason) => unreadable.push(UnreadablePack { file_name, reason }),
            }
        }
        Ok(PackSet::from_parts(packs, unreadable, unknown))
    }

    fn open_pack(&self, file_name: &str) -> Result<Option<File>, String> {
        if let Some(authority) = &self.authority {
            return authority
                .open_regular_file(&format!("{PACK_DIR}/{file_name}"))
                .map_err(|e| e.message);
        }
        let path = self.paths.objects_dir.join("pack").join(file_name);
        match fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_symlink() => Err("pack path is a symlink".into()),
            Ok(_) => match File::open(&path) {
                Ok(file) => Ok(Some(file)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.to_string()),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    /// After a miss everywhere: has the pack directory changed since the
    /// set was loaded (a merge by another process)? Returns the fresh set
    /// when it has.
    fn changed_pack_set(&self, seen: &PackSet) -> Result<Option<Arc<PackSet>>, CheckpointError> {
        let fresh = self.refresh_pack_set()?;
        let key = |s: &PackSet| {
            let mut v = s.pack_names();
            v.extend(s.unreadable.iter().map(|u| u.file_name.clone()));
            v.sort();
            v
        };
        Ok((key(&fresh) != key(seen)).then_some(fresh))
    }

    /// Read and rehash one packed copy.
    fn read_packed(
        &self,
        set: &PackSet,
        loc: &pack::Loc,
        hash: &ContentHash,
    ) -> Result<Vec<u8>, CheckpointError> {
        if loc.entry.len > MAX_READ_BYTES {
            return Err(too_large(hash, loc.entry.len));
        }
        let bytes = set
            .pack(loc)
            .read_entry(&loc.entry)
            .map_err(|error| unreadable_io(hash, &error))?;
        let actual = sha256_hex(&bytes);
        if actual != hash.as_str() {
            return Err(corrupt(hash, &actual));
        }
        Ok(bytes)
    }

    /// Some pack could not be loaded, so "absent" is not an answer.
    fn pack_cannot_tell(&self, hash: &ContentHash, set: &PackSet) -> CheckpointError {
        let cause = set
            .unreadable
            .iter()
            .map(|u| format!("{}: {}", u.file_name, u.reason))
            .collect::<Vec<_>>()
            .join("; ");
        unreadable(
            hash,
            "UNKNOWN",
            "Pack",
            format!("not found, and unreadable pack(s) may hold it ({cause})"),
        )
    }

    fn pack_set_for(&self, hash: &ContentHash) -> Result<Arc<PackSet>, CheckpointError> {
        self.pack_set()
            .map_err(|error| unreadable(hash, "UNKNOWN", "PackDir", error.message))
    }

    /// Read a blob, ALWAYS re-hashing the stored bytes and comparing against
    /// the address they were filed under (`src/cas.mjs:134`). Packs are
    /// consulted first (no syscall to locate), then the loose file. A copy
    /// that fails its rehash is skipped in favour of the next copy; only
    /// when no copy verifies is `cas/corrupt-object` answered, and the
    /// bytes are NEVER served. Unlike the JS, the corrupt object is left in
    /// place (read-only nucleus; see crate docs).
    pub fn read_bytes(&self, hash: &ContentHash) -> Result<Vec<u8>, CheckpointError> {
        let raw: RawHash = raw_from_hex(hash.as_str()).expect("ContentHash is validated hex");
        let mut set = self.pack_set_for(hash)?;
        let mut packed_failure: Option<CheckpointError> = None;
        let mut retried = false;
        loop {
            for loc in set.locations(&raw) {
                match self.read_packed(&set, &loc, hash) {
                    Ok(bytes) => return Ok(bytes),
                    Err(error) => {
                        packed_failure.get_or_insert(error);
                    }
                }
            }
            match self.read_loose(hash) {
                Ok(bytes) => return Ok(bytes),
                Err(error) if error.code == "cas/missing-object" => {
                    if let Some(failure) = packed_failure.take() {
                        return Err(failure);
                    }
                    if !retried {
                        retried = true;
                        if let Some(fresh) = self.changed_pack_set(&set)? {
                            set = fresh;
                            continue;
                        }
                    }
                    if set.has_unreadable() {
                        return Err(self.pack_cannot_tell(hash, &set));
                    }
                    return Err(error);
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Presence check (`src/cas.mjs:58-83`): ENOENT is the recognized
    /// absence (`Ok(false)`); anything else propagates as unreadable. A
    /// packed object is answered from the index alone.
    pub fn has(&self, hash: &ContentHash) -> Result<bool, CheckpointError> {
        let raw: RawHash = raw_from_hex(hash.as_str()).expect("ContentHash is validated hex");
        let set = self.pack_set_for(hash)?;
        if set.contains(&raw) {
            return Ok(true);
        }
        if self.has_loose(hash)? {
            return Ok(true);
        }
        if let Some(fresh) = self.changed_pack_set(&set)? {
            if fresh.contains(&raw) {
                return Ok(true);
            }
            if fresh.has_unreadable() {
                return Err(self.pack_cannot_tell(hash, &fresh));
            }
            return Ok(false);
        }
        if set.has_unreadable() {
            return Err(self.pack_cannot_tell(hash, &set));
        }
        Ok(false)
    }

    /// Byte length of the stored object. Rust addition (the JS `BlobStore`
    /// has no `size`); same discipline as the read path: ENOENT refuses
    /// `cas/missing-object`, anything else unreadable is `Err`, never
    /// coerced to 0. A packed object is answered from the index alone.
    pub fn size(&self, hash: &ContentHash) -> Result<u64, CheckpointError> {
        let raw: RawHash = raw_from_hex(hash.as_str()).expect("ContentHash is validated hex");
        let set = self.pack_set_for(hash)?;
        if let Some(len) = set.size_of(&raw) {
            return Ok(len);
        }
        match self.size_loose(hash) {
            Err(error) if error.code == "cas/missing-object" => {
                if let Some(fresh) = self.changed_pack_set(&set)? {
                    if let Some(len) = fresh.size_of(&raw) {
                        return Ok(len);
                    }
                    if fresh.has_unreadable() {
                        return Err(self.pack_cannot_tell(hash, &fresh));
                    }
                } else if set.has_unreadable() {
                    return Err(self.pack_cannot_tell(hash, &set));
                }
                Err(error)
            }
            other => other,
        }
    }

    /// The loose-object half of [`BlobReader::read_bytes`]. A mismatch is
    /// `cas/corrupt-object` and the bytes are NEVER served.
    fn read_loose(&self, hash: &ContentHash) -> Result<Vec<u8>, CheckpointError> {
        if let Some(authority) = &self.authority {
            let bytes = authority
                .read_file_bounded(
                    &self.rel_for(hash),
                    checkpoint_fs::ByteBudget::custom("cas-object", MAX_READ_BYTES),
                )?
                .ok_or_else(|| missing(hash))?;
            let actual = sha256_hex(&bytes);
            if actual != hash.as_str() {
                return Err(corrupt(hash, &actual));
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
            return Err(corrupt(hash, &actual));
        }
        Ok(bytes)
    }

    fn has_loose(&self, hash: &ContentHash) -> Result<bool, CheckpointError> {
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

    fn size_loose(&self, hash: &ContentHash) -> Result<u64, CheckpointError> {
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

/// `cas/corrupt-object`: the bytes at one location do not hash to the
/// address. Detail shape is the JS one with `quarantined: null`.
fn corrupt(hash: &ContentHash, actual: &str) -> CheckpointError {
    integrity_error(
        "cas/corrupt-object",
        format!(
            "object {hash} failed verification (bytes hash to {actual}); not quarantined (read-only nucleus)"
        ),
        JsonObject::from([
            ("hash", JsonValue::from(hash.as_str())),
            ("actual", JsonValue::from(actual)),
            ("quarantined", JsonValue::Null),
        ]),
    )
}

/// `objects/pack/` could not be listed: cannot-tell for everything.
fn pack_dir_unreadable(error: &io::Error) -> CheckpointError {
    refusal(
        "cas/pack-dir-unreadable",
        format!("objects/pack could not be listed: {error}"),
        JsonObject::from([
            ("code", JsonValue::from(os_code(error))),
            ("cause", JsonValue::from(error.to_string())),
        ]),
    )
}
