//! checkpoint-cas — bounded read-only access to the content-addressed object
//! store.
//!
//! Ordinary reads prove the SHA-256 store address. Reads with a caller
//! verifier can establish an independent identity for the returned bytes,
//! using SHA-256 only when that verifier refuses a copy.
//!
//! # A read never mutates the store
//!
//! When a read cannot find a usable copy, a store-address mismatch can be
//! reported as `cas/corrupt-object` with detail
//! `{hash, actual, quarantined: null}`. The bytes are left in place.
//! The message says `not quarantined (this was a read-only check)`: claiming a
//! quarantine that did not happen would be a lie. Codes and detail are what
//! callers match on.
//!
//! The quarantine itself lives on the WRITE side: when
//! `checkpoint_store::Publisher::publish_bytes` meets a corrupt object at an
//! address whose correct bytes the caller holds, it moves the damaged bytes
//! to `quarantine/<hash>.<actual[0..8]>.bin` (never deleting them),
//! republishes the verified bytes, and reports
//! `repaired: {quarantined: <path>}` on its receipt (see that module's
//! "Corrupt-object repair"). Reads leave every copy in place.
//!
//! # Root containment and symlinks (fail closed)
//!
//! Every path is derived from `checkpoint-format::layout` and the validated
//! `ContentHash` (`^[0-9a-f]{64}$`), so `..` is impossible by construction.
//! The object file is inspected with `symlink_metadata` and a symlinked
//! object file is reported as UNREADABLE rather than read through (a symlink
//! inside `objects/` is never produced by the engine's own write path).
//! Residual gap: intermediate components (`objects/`, `objects/<hh>/`) are
//! resolved by the OS, so a symlink there is followed. Only the final
//! object-file component is pinned no-follow.
//!
//! # Bounded reads
//!
//! [`BlobReader::read_bytes`] / [`BlobReader::read_all`] refuse any object
//! over [`MAX_READ_BYTES`] (= `MAX_CAPTURE_FILE_BYTES`, 256 MiB: no
//! legitimate store can contain a larger blob, because capture refuses such
//! files by name) with
//! the typed refusal `cas/object-too-large` instead of OOMing. The cap is
//! checked on the metadata size before reading AND enforced while reading
//! (the read is capped at `MAX_READ_BYTES + 1`), so a file that grows
//! between inspection and open is still bounded. `has`/`size` do not apply
//! the cap: presence and length are facts, not reads.
//!
//! # Three separate facts in the error surface
//!
//! - missing (ENOENT anywhere at the object path): `has` answers `false`;
//!   `size`/`read_bytes` refuse `cas/missing-object` (message
//!   `object <hash> is not in this store`, detail `{hash}`).
//! - corrupt (store-address rehash mismatch): rejected copy, reported as
//!   `cas/corrupt-object` with detail `{hash, actual, quarantined: null}`
//!   when that failure determines the result.
//! - unreadable (any other I/O error, or a symlinked object file): the error
//!   `cas/object-unreadable`, NEVER collapsed into absent. Its `detail.code`
//!   is the errno spelling (`"EACCES"`, ...) that the cannot-tell surfaces
//!   read, so the detail carries `code` via [`os_code()`], plus `io_kind`
//!   (the `std::io::ErrorKind` debug name, or `"Symlink"`) and `cause` (the
//!   OS message or the symlink explanation) as diagnostics.
//!
//! # Codes
//!
//! `cas/bad-hash`, `cas/missing-object`, `cas/corrupt-object` and
//! `cas/bad-descriptor` are stable, with stable messages. Two more exist:
//!
//! - `cas/object-unreadable` — unreadable/symlinked object.
//! - `cas/object-too-large` — the read cap above.
//!
//! `size()` follows the same ENOENT/unreadable discipline as `read_bytes`.
//!
//! # Descriptor hash coercion
//!
//! `read_all` accepts only `kind == "whole"` (anything else is
//! `cas/bad-descriptor`, detail `{descriptor}`). The `hash` must then be a
//! 64-hex string (`cas/bad-hash`); a non-string is rendered in the refusal
//! message the way a dynamically typed host prints it (`null`, `true`, `1`,
//! `[object Object]`, array elements joined with `,`). A MISSING `hash` key
//! prints `undefined` in the message while the detail carries `null`:
//! `JsonValue` cannot represent `undefined`.

#![forbid(unsafe_code)]

use std::fs::{self, File, Metadata};
use std::io::{self, Read, Seek};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use checkpoint_format::error::{integrity_error, refusal};
use checkpoint_format::{
    os_code, sha256_hex, CheckpointError, ContentHash, JsonObject, JsonValue, Sha256, StorePaths,
};

pub mod pack;

use pack::{
    hex_from_raw, pack_stem, raw_from_hex, PackFile, PackSet, RawHash, UnreadablePack,
    UnreadablePackCause, PACK_DIR,
};

type PackLoadError = (UnreadablePackCause, String);
type ListedPackEntry = (String, Result<checkpoint_fs::EntryKind, PackLoadError>);

/// The CAS read cap: `MAX_CAPTURE_FILE_BYTES` (256 MiB), the size at which
/// capture refuses a file by name. No legitimate store holds a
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
/// The pinned public surface: [`BlobReader::new`],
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

    /// `objects/<hh>/<hash>`. The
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
                        "object path is a symlink; ckpt does not follow it",
                    ))
                } else {
                    Ok(Some(metadata))
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match self.blocked_shard(hash) {
                    Some(blocked) => Err(blocked),
                    None => Ok(None),
                }
            }
            Err(error) => Err(unreadable_io(hash, &error)),
        }
    }

    /// Windows answers `file\child` with ERROR_PATH_NOT_FOUND, the same code
    /// as a path that is simply not there, so a regular file (or a link)
    /// standing where the shard directory belongs would read as an absent
    /// object. POSIX says ENOTDIR and the caller refuses; here the shard is
    /// asked for directly so the answer is the same: cannot-tell, never absent.
    #[cfg(windows)]
    fn blocked_shard(&self, hash: &ContentHash) -> Option<CheckpointError> {
        let shard = self.paths.objects_dir.join(hash.shard());
        match fs::symlink_metadata(&shard) {
            Ok(metadata) if !metadata.is_dir() => Some(unreadable(
                hash,
                "ENOTDIR",
                "NotADirectory",
                "the shard directory is not a directory",
            )),
            _ => None,
        }
    }

    #[cfg(not(windows))]
    fn blocked_shard(&self, _hash: &ContentHash) -> Option<CheckpointError> {
        None
    }

    // ------------------------------------------------------------------
    // Packs (see `pack` and docs/STORE-FORMAT.md §11)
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
        let mut entries: Vec<ListedPackEntry> = Vec::new();
        if let Some(authority) = &self.authority {
            if let Some(listed) = authority.read_dir(PACK_DIR)? {
                for entry in listed {
                    entries.push((entry.name.to_string_lossy().into_owned(), Ok(entry.kind)));
                }
            }
        } else {
            match fs::read_dir(self.paths.objects_dir.join("pack")) {
                Ok(dir) => {
                    for entry in dir {
                        let entry = entry.map_err(|e| pack_dir_unreadable(&e))?;
                        let kind = match entry.file_type() {
                            Ok(t) => Ok(checkpoint_fs::EntryKind::from(t)),
                            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                            Err(e) => Err((UnreadablePackCause::Io, format!("i/o error: {e}"))),
                        };
                        entries.push((entry.file_name().to_string_lossy().into_owned(), kind));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(pack_dir_unreadable(&error)),
            }
        }
        Ok(self.load_pack_set_entries(previous, entries))
    }

    fn load_pack_set_entries(
        &self,
        previous: Option<&PackSet>,
        mut entries: Vec<ListedPackEntry>,
    ) -> PackSet {
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut packs: Vec<Arc<PackFile>> = Vec::new();
        let mut unreadable = Vec::new();
        let mut unknown = Vec::new();
        for (file_name, kind) in entries {
            let Some(stem) = pack_stem(&file_name).map(str::to_string) else {
                unknown.push(file_name);
                continue;
            };
            let kind = match kind {
                Ok(checkpoint_fs::EntryKind::Unknown) => {
                    // Only rooted listings report Unknown (std's
                    // `DirEntry::file_type()` resolves DT_UNKNOWN itself), so
                    // there is always an authority here. Without one the type
                    // cannot be told, which is never a panic and never a path
                    // lookup: the pack reads as unreadable (CANNOT TELL).
                    match &self.authority {
                        None => Err((
                            UnreadablePackCause::Io,
                            "i/o error: the entry's type was not reported".to_string(),
                        )),
                        Some(authority) => {
                            match authority.metadata(&format!("{PACK_DIR}/{file_name}")) {
                                Ok(Some(meta)) => Ok(meta.kind),
                                // Merged away between the listing and metadata.
                                Ok(None) => continue,
                                Err(error) => {
                                    Err((UnreadablePackCause::Io, format!("i/o error: {error}")))
                                }
                            }
                        }
                    }
                }
                other => other,
            };
            match kind {
                Ok(checkpoint_fs::EntryKind::File) => {}
                Ok(_) => {
                    unreadable.push(UnreadablePack {
                        file_name,
                        cause: UnreadablePackCause::NotRegular,
                        reason: "not a regular file".into(),
                    });
                    continue;
                }
                Err((cause, reason)) => {
                    unreadable.push(UnreadablePack {
                        file_name,
                        cause,
                        reason,
                    });
                    continue;
                }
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
                        cause: error.cause(),
                        reason: error.to_string(),
                    }),
                },
                // Merged away between the listing and the open.
                Ok(None) => {}
                Err((cause, reason)) => unreadable.push(UnreadablePack {
                    file_name,
                    cause,
                    reason,
                }),
            }
        }
        PackSet::from_parts(packs, unreadable, unknown)
    }

    fn open_pack(&self, file_name: &str) -> Result<Option<File>, PackLoadError> {
        if let Some(authority) = &self.authority {
            return authority
                .open_regular_file(&format!("{PACK_DIR}/{file_name}"))
                .map_err(|e| {
                    if e.kind == checkpoint_format::ErrorKind::Io {
                        (UnreadablePackCause::Io, format!("i/o error: {}", e.message))
                    } else if e.code == "fs/type-mismatch" {
                        (UnreadablePackCause::NotRegular, e.message)
                    } else {
                        (UnreadablePackCause::Io, e.message)
                    }
                });
        }
        let path = self.paths.objects_dir.join("pack").join(file_name);
        match fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_symlink() => Err((
                UnreadablePackCause::NotRegular,
                "pack path is a symlink".into(),
            )),
            Ok(m) if !m.file_type().is_file() => {
                Err((UnreadablePackCause::NotRegular, "not a regular file".into()))
            }
            Ok(_) => match checkpoint_fs::wait_limit::bounded(|| File::open(&path)) {
                Ok(file) => Ok(Some(file)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err((UnreadablePackCause::Io, format!("i/o error: {e}"))),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err((UnreadablePackCause::Io, format!("i/o error: {e}"))),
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

    /// Read one packed copy.
    fn read_packed(
        &self,
        set: &PackSet,
        loc: &pack::Loc,
        hash: &ContentHash,
        max_bytes: u64,
        verify_oversized: bool,
    ) -> Result<Vec<u8>, CheckpointError> {
        let pack = set.pack(loc);
        if loc.entry.len > max_bytes {
            if verify_oversized {
                let digest = pack
                    .hash_entry(&loc.entry)
                    .map_err(|error| unreadable_io(hash, &error))?;
                verify_hash(hash, &hex_from_raw(&digest))?;
            }
            return Err(too_large(hash, loc.entry.len, max_bytes));
        }
        pack.read_entry(&loc.entry)
            .map_err(|error| unreadable_io(hash, &error))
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
    /// the address they were filed under. Packs are
    /// consulted first (no syscall to locate), then the loose file. A copy
    /// that fails its rehash is skipped in favour of the next copy; only
    /// when no copy verifies is `cas/corrupt-object` answered, and the
    /// bytes are NEVER served. The corrupt object is left in
    /// place (read-only nucleus; see crate docs).
    pub fn read_bytes(&self, hash: &ContentHash) -> Result<Vec<u8>, CheckpointError> {
        self.read_bytes_with_limit(hash, MAX_READ_BYTES, false, address_only(hash))
    }

    /// Load at most `max_bytes` (capped at the normal CAS read limit).
    /// Oversized objects are verified by streaming before reporting
    /// `cas/object-too-large`. The limit also applies to fallback copies.
    pub fn read_bytes_bounded(
        &self,
        hash: &ContentHash,
        max_bytes: u64,
    ) -> Result<Vec<u8>, CheckpointError> {
        self.read_bytes_with_limit(
            hash,
            max_bytes.min(MAX_READ_BYTES),
            true,
            address_only(hash),
        )
    }

    /// Read with the usual framing and size checks, then verify the bytes
    /// against an independently known identity. The verifier must establish
    /// the identity of the exact bytes it is passed. If it refuses, check the
    /// same bytes against their store address to distinguish store damage
    /// from a disagreement with the caller's expected identity. Skip copies
    /// that fail both checks. If the store address matches, return the
    /// verifier's error.
    pub fn read_bytes_with_verifier(
        &self,
        hash: &ContentHash,
        mut verify: impl FnMut(&[u8]) -> Result<(), CheckpointError>,
    ) -> Result<Vec<u8>, CheckpointError> {
        self.read_bytes_with_limit(hash, MAX_READ_BYTES, false, |bytes| match verify(bytes) {
            Ok(()) => Ok(None),
            Err(mismatch) => {
                verify_address(hash, bytes)?;
                Ok(Some(mismatch))
            }
        })
    }

    /// `verify` answers `Err` to reject this copy and try the next one,
    /// `Ok(Some(error))` for an authoritative identity mismatch that ends
    /// the search, and `Ok(None)` to serve the copy.
    fn read_bytes_with_limit(
        &self,
        hash: &ContentHash,
        max_bytes: u64,
        verify_oversized: bool,
        mut verify: impl FnMut(&[u8]) -> Result<Option<CheckpointError>, CheckpointError>,
    ) -> Result<Vec<u8>, CheckpointError> {
        let mut checked = |bytes: Vec<u8>| match verify(&bytes)? {
            None => Ok(Ok(bytes)),
            Some(mismatch) => Ok(Err(mismatch)),
        };
        let raw: RawHash = raw_from_hex(hash.as_str()).expect("ContentHash is validated hex");
        let mut set = self.pack_set_for(hash)?;
        let mut packed_failure: Option<CheckpointError> = None;
        let mut retried = false;
        loop {
            for loc in set.locations(&raw) {
                match self
                    .read_packed(&set, &loc, hash, max_bytes, verify_oversized)
                    .and_then(&mut checked)
                {
                    Ok(result) => return result,
                    // This copy verified, so it answers just like a copy
                    // whose bytes fit. Only failed reads try another copy.
                    Err(error) if verify_oversized && error.code == "cas/object-too-large" => {
                        return Err(error);
                    }
                    Err(error) => {
                        packed_failure.get_or_insert(error);
                    }
                }
            }
            let loose = if verify_oversized {
                self.read_loose_verified(hash, max_bytes)
            } else {
                self.read_loose(hash, max_bytes)
            };
            match loose.and_then(&mut checked) {
                Ok(result) => return result,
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

    /// Presence check: ENOENT is the recognized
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

    /// Byte length of the stored object. Same discipline as the read path:
    /// ENOENT refuses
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

    /// Read one loose copy, bounded by `max_bytes`. The caller verifies it.
    fn read_loose(&self, hash: &ContentHash, max_bytes: u64) -> Result<Vec<u8>, CheckpointError> {
        if let Some(authority) = &self.authority {
            return authority
                .read_file_bounded(
                    &self.rel_for(hash),
                    checkpoint_fs::ByteBudget::custom("cas-object", max_bytes),
                )?
                .ok_or_else(|| missing(hash));
        }
        let metadata = match self.object_metadata(hash)? {
            Some(metadata) => metadata,
            None => return Err(missing(hash)),
        };
        if metadata.len() > max_bytes {
            return Err(too_large(hash, metadata.len(), max_bytes));
        }
        let file = self.open_loose(hash)?;
        // Bounded even if the file grew between metadata and open.
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(max_bytes + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| unreadable_io(hash, &error))?;
        if bytes.len() as u64 > max_bytes {
            return Err(too_large(hash, bytes.len() as u64, max_bytes));
        }
        Ok(bytes)
    }

    /// The bounded read that streams an oversized loose copy through
    /// SHA-256 before refusing it. A copy that fits is returned for the
    /// caller to verify. Keep the same open handle from the size check
    /// through hashing.
    fn read_loose_verified(
        &self,
        hash: &ContentHash,
        max_bytes: u64,
    ) -> Result<Vec<u8>, CheckpointError> {
        let mut file = if let Some(authority) = &self.authority {
            authority
                .open_regular_file(&self.rel_for(hash))?
                .ok_or_else(|| missing(hash))?
        } else {
            let metadata = self.object_metadata(hash)?.ok_or_else(|| missing(hash))?;
            check_regular(hash, &metadata)?;
            self.open_loose(hash)?
        };
        let metadata = file
            .metadata()
            .map_err(|error| unreadable_io(hash, &error))?;
        check_regular(hash, &metadata)?;
        let size = if metadata.len() > max_bytes {
            let size = verify_loose_stream(&mut file, hash, &[])?;
            if size > max_bytes {
                return Err(too_large(hash, size, max_bytes));
            }
            // It shrank while being read. Rewind and verify the bytes that
            // will actually be returned to the caller.
            file.rewind().map_err(|error| unreadable_io(hash, &error))?;
            size
        } else {
            metadata.len()
        };
        let mut bytes = Vec::with_capacity(size as usize);
        file.by_ref()
            .take(max_bytes + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| unreadable_io(hash, &error))?;
        if bytes.len() as u64 > max_bytes {
            let size = verify_loose_stream(&mut file, hash, &bytes)?;
            return Err(too_large(hash, size, max_bytes));
        }
        Ok(bytes)
    }

    fn open_loose(&self, hash: &ContentHash) -> Result<File, CheckpointError> {
        let path = self.path_for(hash);
        checkpoint_fs::wait_limit::bounded(|| File::open(&path)).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                // Removed between inspection and open: reads as missing.
                missing(hash)
            } else {
                unreadable_io(hash, &error)
            }
        })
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

    /// Read the whole content of a descriptor.
    /// `{kind: "whole", hash}` is the ONLY legal shape; anything else is
    /// refused BY NAME with `cas/bad-descriptor` (stable message and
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

fn check_regular(hash: &ContentHash, metadata: &Metadata) -> Result<(), CheckpointError> {
    if metadata.is_file() {
        Ok(())
    } else {
        Err(unreadable(
            hash,
            "UNKNOWN",
            "Special",
            "object is not a regular file",
        ))
    }
}

/// Verify the full object, including any prefix already read from this handle.
fn verify_loose_stream(
    file: &mut File,
    hash: &ContentHash,
    prefix: &[u8],
) -> Result<u64, CheckpointError> {
    let mut digest = Sha256::new();
    digest.update(prefix);
    let mut size = prefix.len() as u64;
    let mut chunk = [0; 64 * 1024];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                digest.update(&chunk[..n]);
                size += n as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(unreadable_io(hash, &error)),
        }
    }
    verify_hash(hash, &hex_from_raw(&digest.finalize()))?;
    Ok(size)
}

fn verify_hash(hash: &ContentHash, actual: &str) -> Result<(), CheckpointError> {
    if actual == hash.as_str() {
        Ok(())
    } else {
        Err(corrupt(hash, actual))
    }
}

/// `cas/missing-object`.
fn missing(hash: &ContentHash) -> CheckpointError {
    refusal(
        "cas/missing-object",
        format!("object {hash} is not in this store"),
        JsonObject::from([("hash", JsonValue::from(hash.as_str()))]),
    )
}

/// `cas/object-unreadable` for a raw I/O error. `detail.code` carries the
/// errno spelling (`checkpoint_format::os_code`) — the bytes cannot-tell
/// surfaces read.
fn unreadable_io(hash: &ContentHash, error: &io::Error) -> CheckpointError {
    unreadable(
        hash,
        os_code(error),
        &format!("{:?}", error.kind()),
        error.to_string(),
    )
}

/// `cas/object-unreadable` (Rust-only): the object exists but cannot be
/// read through — cannot-tell, never absent. `code` is the errno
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
fn too_large(hash: &ContentHash, size: u64, limit: u64) -> CheckpointError {
    refusal(
        "cas/object-too-large",
        format!("object {hash} is {size} bytes, over the {limit}-byte read cap"),
        JsonObject::from([
            ("hash", JsonValue::from(hash.as_str())),
            ("size", JsonValue::Int(clamp_i64(size))),
            ("limit", JsonValue::Int(limit as i64)),
        ]),
    )
}

/// `cas/bad-hash` for a descriptor `hash` that is not a string: the same
/// regex gate, after rendering the value as the message prints it.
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

fn verify_address(hash: &ContentHash, bytes: &[u8]) -> Result<(), CheckpointError> {
    verify_hash(hash, &sha256_hex(bytes))
}

/// The copy verifier of an ordinary read: the SHA-256 store address only.
fn address_only(
    hash: &ContentHash,
) -> impl FnMut(&[u8]) -> Result<Option<CheckpointError>, CheckpointError> + '_ {
    move |bytes| verify_address(hash, bytes).map(|()| None)
}

/// `cas/corrupt-object`: the bytes at one location do not hash to the
/// address. Detail shape: `{hash, actual, quarantined: null}`.
fn corrupt(hash: &ContentHash, actual: &str) -> CheckpointError {
    integrity_error(
        "cas/corrupt-object",
        format!(
            "object {hash} failed verification (bytes hash to {actual}); not quarantined (this was a read-only check)"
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_file_type_io_error_is_cannot_tell_not_damaged() {
        let paths = checkpoint_format::layout(std::path::Path::new("/nonexistent-ckpt-test"));
        let reader = BlobReader::new(&paths);
        let pack_file = format!("{}.pack", "a".repeat(64));
        let set = reader.load_pack_set_entries(
            None,
            vec![
                (
                    pack_file.clone(),
                    Err((
                        UnreadablePackCause::Io,
                        "i/o error: permission denied".into(),
                    )),
                ),
                (
                    "README".into(),
                    Err((
                        UnreadablePackCause::Io,
                        "i/o error: permission denied".into(),
                    )),
                ),
            ],
        );
        assert_eq!(set.unknown, vec!["README".to_string()]);
        assert_eq!(set.unreadable.len(), 1);
        assert_eq!(set.unreadable[0].file_name, pack_file);
        assert_eq!(set.unreadable[0].cause, UnreadablePackCause::Io);
        assert!(
            set.unreadable[0].reason.starts_with("i/o error:"),
            "got: {}",
            set.unreadable[0].reason
        );
    }
}
