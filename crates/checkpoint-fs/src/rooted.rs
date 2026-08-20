//! `RootedDir` — the public root-handle abstraction (FS-THREAT-MODEL §3).
//!
//! One opened directory is the authority. Every operation takes a relative
//! path string, validates it (C5, via [`crate::path::validate_rel_path`]),
//! and resolves it component-by-component through opened handles (C2/R1) —
//! no absolute path is ever re-resolved after [`RootedDir::open`]. Absence
//! (ENOENT) is an answer (`Ok(None)`), not an error (C8/R3); everything else
//! is a typed [`CheckpointError`].

use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::{CheckpointError, JsonObject};

use crate::backend::{DirEntryInfo, DirHandle, EntryKind, EntryMeta, HandleIdentity};
use crate::budget::ByteBudget;
use crate::error::{budget_exceeded, io as io_err, type_mismatch};
use crate::path::validate_rel_path;

/// Streaming read chunk: 64 KiB, the only allocation a streaming read ever
/// makes regardless of file size or budget (R4/B5).
const STREAM_CHUNK: usize = 64 * 1024;

/// Linux `ELOOP`: a terminal symlink met under `O_NOFOLLOW`.
const ELOOP: i32 = 40;

/// The result of a streaming read: how many bytes were actually streamed
/// (the length actually hashed/read is what callers record — the governing
/// doc's "record the length actually hashed", §"Stable capture").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamOutcome {
    pub bytes: u64,
}

/// The result of a durable publication: whether the parent-directory fsync
/// actually ran (R5 — `false` is the honest win32 answer; always `true` on
/// this platform when fsync was requested).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublishOutcome {
    pub dir_synced: bool,
}

/// Mirrors `durable.mjs`'s `fsync` option: `true` = atomicity + durability
/// (the store default), `false` = atomicity only (restore content writes,
/// `CONTENT_WRITE_FSYNC = false`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublishOptions {
    pub fsync: bool,
}

impl PublishOptions {
    pub const DURABLE: PublishOptions = PublishOptions { fsync: true };
    pub const ATOMIC_ONLY: PublishOptions = PublishOptions { fsync: false };
}

/// A directory tree rooted at an opened handle, with its identity witnessed
/// at open time (R2).
pub struct RootedDir<D: DirHandle> {
    root: D,
    identity: HandleIdentity,
}

impl<D: DirHandle> RootedDir<D> {
    /// Acquire the root: open `path` as a directory and witness its identity
    /// (§4 acquisition step — the only ambient path resolution in the crate).
    pub fn open(path: &Path) -> Result<Self, CheckpointError> {
        let root =
            D::open_root(path).map_err(|e| io_err(e, "open root", &path.display().to_string()))?;
        let identity = root
            .identity()
            .map_err(|e| io_err(e, "witness root identity", &path.display().to_string()))?;
        Ok(RootedDir { root, identity })
    }

    /// The identity witnessed at open time (R2).
    pub fn identity(&self) -> HandleIdentity {
        self.identity
    }

    /// Re-witness the root handle. The handle pins the directory, so a
    /// mismatch is impossible without fd misuse; this exists so authority
    /// types can make revalidation explicit (§4).
    pub fn revalidate(&self) -> Result<(), CheckpointError> {
        let now = self
            .root
            .identity()
            .map_err(|e| io_err(e, "revalidate root", "<root>"))?;
        if now != self.identity {
            return Err(checkpoint_format::error::refusal(
                "fs/root-identity-changed",
                "the root handle no longer has the identity witnessed at open",
                JsonObject::new(),
            ));
        }
        Ok(())
    }

    /// lstat-style metadata for `rel` without following a terminal symlink
    /// (C3). `Ok(None)` = absent.
    pub fn metadata(&self, rel: &str) -> Result<Option<EntryMeta>, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let (dir, last) = match self.walk_parent(&components, rel)? {
            Some(pair) => pair,
            None => return Ok(None),
        };
        match dir.symlink_metadata(OsStr::new(last)) {
            Ok(meta) => Ok(Some(meta)),
            Err(e) if is_absent(&e) => Ok(None),
            Err(e) => Err(io_err(e, "metadata", rel)),
        }
    }

    /// Enumerate the directory at `rel`. `Ok(None)` = absent. Streaming-safe
    /// under concurrent mutation (R3): entries may name files that vanish
    /// before a later open, which then answers absent.
    pub fn read_dir(&self, rel: &str) -> Result<Option<Vec<DirEntryInfo>>, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let dir = match self.walk(&components, rel)? {
            Some(dir) => dir,
            None => return Ok(None),
        };
        dir.entries()
            .map(Some)
            .map_err(|e| io_err(e, "read_dir", rel))
    }

    /// Stream the regular file at `rel` into `sink` under `budget`.
    ///
    /// The type check and the size check happen on the opened handle
    /// (C4; `files-lane.mjs:427-434` measures the size from the handle).
    /// A file over budget refuses BEFORE a single byte is read — a sparse
    /// oversized file never allocates or reads its nominal size. A file
    /// that grows past the budget mid-stream refuses at the breach.
    /// `Ok(None)` = absent; `Err(fs/type-mismatch)` = not a regular file.
    pub fn stream_file(
        &self,
        rel: &str,
        budget: ByteBudget,
        sink: &mut dyn Write,
    ) -> Result<Option<StreamOutcome>, CheckpointError> {
        self.stream(rel, budget, sink)
    }

    /// Stream the regular file at `rel`, hashing as it goes, under `budget`.
    /// Returns the sha256 hex of exactly the bytes streamed.
    pub fn hash_file_streaming(
        &self,
        rel: &str,
        budget: ByteBudget,
    ) -> Result<Option<(StreamOutcome, String)>, CheckpointError> {
        use sha2::Digest;
        let mut hasher = sha2::Sha256::new();
        let outcome = match self.stream(rel, budget, &mut HashSink(&mut hasher))? {
            Some(outcome) => outcome,
            None => return Ok(None),
        };
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
        }
        Ok(Some((outcome, hex)))
    }

    /// Bounded whole-file read for small roles (config/head/record). The
    /// budget is explicit, so this can never allocate beyond the role's
    /// ceiling — the §8 law is about UNBOUNDED `Vec<u8>` returns, not
    /// bounded ones.
    pub fn read_file_bounded(
        &self,
        rel: &str,
        budget: ByteBudget,
    ) -> Result<Option<Vec<u8>>, CheckpointError> {
        let mut buf = Vec::new();
        match self.stream_file(rel, budget, &mut buf)? {
            Some(_) => Ok(Some(buf)),
            None => Ok(None),
        }
    }

    /// The shared streaming core: validate, walk, type-check, budget-check,
    /// stream.
    fn stream(
        &self,
        rel: &str,
        budget: ByteBudget,
        sink: &mut dyn Write,
    ) -> Result<Option<StreamOutcome>, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let (dir, last) = match self.walk_parent(&components, rel)? {
            Some(pair) => pair,
            None => return Ok(None),
        };
        // Classify from lstat first so a FIFO/socket gets `fs/type-mismatch`
        // instead of a raw ENXIO; the open below re-verifies on the handle,
        // closing the check-to-use window (A3).
        match dir.symlink_metadata(OsStr::new(last)) {
            Ok(meta) => {
                if meta.kind != EntryKind::File {
                    return Err(type_mismatch(rel, "regular file", meta.kind.describe()));
                }
            }
            Err(e) if is_absent(&e) => return Ok(None),
            Err(e) => return Err(io_err(e, "inspect", rel)),
        }
        let mut file = match dir.open_file(OsStr::new(last)) {
            Ok(file) => file,
            Err(e) if is_absent(&e) => return Ok(None), // vanished since lstat (R3)
            Err(e) if e.raw_os_error() == Some(ELOOP) => {
                // Swapped to a symlink between lstat and open (A3): contained
                // by no-follow, reported typed.
                return Err(type_mismatch(rel, "regular file", "symlink"));
            }
            Err(e) => return Err(io_err(e, "open", rel)),
        };
        let stat = file.metadata().map_err(|e| io_err(e, "fstat", rel))?;
        if !stat.is_file() {
            return Err(type_mismatch(rel, "regular file", "special file"));
        }
        if stat.len() > budget.bytes {
            return Err(budget_exceeded(rel, budget.role, stat.len(), budget.bytes));
        }
        let mut buf = [0u8; STREAM_CHUNK];
        let mut total: u64 = 0;
        loop {
            let n = file.read(&mut buf).map_err(|e| io_err(e, "read", rel))?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > budget.bytes {
                // Grew past the budget between fstat and read (A3).
                return Err(budget_exceeded(rel, budget.role, total, budget.bytes));
            }
            sink.write_all(&buf[..n])
                .map_err(|e| io_err(e, "consume", rel))?;
        }
        Ok(Some(StreamOutcome { bytes: total }))
    }

    /// Create the directory chain for `rel` (every component a real
    /// directory, type-checked on open). Mirrors `ensureDir` in durable.mjs.
    pub fn ensure_dir_all(&self, rel: &str) -> Result<(), CheckpointError> {
        let components = validate_rel_path(rel)?;
        let mut dir = self.root_handle_clone()?;
        for component in &components {
            let name = OsStr::new(component);
            match dir.open_subdir(name) {
                Ok(child) => dir = child,
                Err(e) if is_absent(&e) => {
                    dir.create_dir(name)
                        .or_else(|e| {
                            // Lost a creation race: re-open, which also
                            // type-checks whatever won the race.
                            if e.kind() == io::ErrorKind::AlreadyExists {
                                Ok(())
                            } else {
                                Err(e)
                            }
                        })
                        .map_err(|e| io_err(e, "create_dir", rel))?;
                    dir = dir.open_subdir(name).map_err(|e| open_subdir_err(e, rel))?;
                }
                Err(e) => return Err(open_subdir_err(e, rel)),
            }
        }
        Ok(())
    }

    /// Atomic destination-local staging + publication, mirroring
    /// `durableWrite` (`src/durable.mjs:68-91`): stage beside the
    /// destination with O_EXCL, write, fsync the file (unless
    /// `fsync: false`), rename over the destination, fsync the parent dir.
    /// Staging is in the destination's own directory, so cross-filesystem
    /// rename is impossible by construction (C7).
    pub fn durable_write(
        &self,
        rel: &str,
        bytes: &[u8],
        options: PublishOptions,
    ) -> Result<PublishOutcome, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let (parent_components, final_name) = components.split_at(components.len() - 1);
        let final_name = &final_name[0];
        if !parent_components.is_empty() {
            self.ensure_dir_all(&parent_components.join("/"))?;
        }
        let dir = self.walk(parent_components, rel)?.ok_or_else(|| {
            // ensure_dir_all just created this chain; absence here means it
            // vanished under us mid-operation (A3) — absent is an answer.
            io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "open destination directory",
                rel,
            )
        })?;
        let staging = staging_name("write");
        let staged = dir
            .create_staging(OsStr::new(&staging))
            .map_err(|e| io_err(e, "stage", rel))?;
        let result = finish_write(&dir, staged, &staging, final_name, bytes, options, rel);
        if result.is_err() {
            let _ = dir.remove_file(OsStr::new(&staging)); // sweep staging (cas.mjs:91-107)
        }
        result
    }

    /// Promote an already-staged, already-fsynced file into place
    /// (`durablePromote`, `src/durable.mjs:86-91`).
    pub fn durable_promote(
        &self,
        parent_rel: &str,
        staging_name: &str,
        final_name: &str,
        options: PublishOptions,
    ) -> Result<PublishOutcome, CheckpointError> {
        let components = validate_rel_path(parent_rel)?;
        let dir = match self.walk(&components, parent_rel)? {
            Some(dir) => dir,
            None => {
                return Err(io_err(
                    io::Error::from(io::ErrorKind::NotFound),
                    "promote",
                    parent_rel,
                ))
            }
        };
        validate_rel_path(staging_name)?;
        validate_rel_path(final_name)?;
        dir.rename(OsStr::new(staging_name), &dir, OsStr::new(final_name))
            .map_err(|e| io_err(e, "rename", parent_rel))?;
        let dir_synced = if options.fsync {
            dir.sync_dir()
                .map_err(|e| io_err(e, "sync dir", parent_rel))?
        } else {
            false
        };
        Ok(PublishOutcome { dir_synced })
    }

    /// Walk all `components` to a directory handle. `Ok(None)` = an
    /// intermediate is absent.
    fn walk(&self, components: &[String], rel: &str) -> Result<Option<D>, CheckpointError> {
        let mut dir = self.root_handle_clone()?;
        for component in components {
            match dir.open_subdir(OsStr::new(component)) {
                Ok(child) => dir = child,
                Err(e) if is_absent(&e) => return Ok(None),
                Err(e) => return Err(open_subdir_err(e, rel)),
            }
        }
        Ok(Some(dir))
    }

    /// Walk to the parent of the last component, returning it and the final
    /// component name.
    fn walk_parent<'a>(
        &self,
        components: &'a [String],
        rel: &str,
    ) -> Result<Option<(D, &'a str)>, CheckpointError> {
        let (parent, last) = components.split_at(components.len() - 1);
        match self.walk(parent, rel)? {
            Some(dir) => Ok(Some((dir, last[0].as_str()))),
            None => Ok(None),
        }
    }

    fn root_handle_clone(&self) -> Result<D, CheckpointError> {
        self.root
            .open_subdir(OsStr::new("."))
            .map_err(|e| io_err(e, "clone root handle", "<root>"))
    }
}

/// Write-fsync-rename-dirsync a staged file into place (durable.mjs:68-91).
fn finish_write<D: DirHandle>(
    dir: &D,
    mut staged: std::fs::File,
    staging: &str,
    final_name: &str,
    bytes: &[u8],
    options: PublishOptions,
    rel: &str,
) -> Result<PublishOutcome, CheckpointError> {
    staged
        .write_all(bytes)
        .map_err(|e| io_err(e, "write staging", rel))?;
    if options.fsync {
        staged
            .sync_all()
            .map_err(|e| io_err(e, "fsync file", rel))?;
    }
    drop(staged);
    dir.rename(OsStr::new(staging), dir, OsStr::new(final_name))
        .map_err(|e| io_err(e, "rename", rel))?;
    let dir_synced = if options.fsync {
        dir.sync_dir().map_err(|e| io_err(e, "sync dir", rel))?
    } else {
        false
    };
    Ok(PublishOutcome { dir_synced })
}

fn is_absent(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound
}

/// ENOTDIR from a walk step means a non-directory where a directory was
/// required; ELOOP means a symlink met under no-follow. Both are typed,
/// never raw errnos to the caller (P4, C3).
fn open_subdir_err(e: io::Error, rel: &str) -> CheckpointError {
    match e.raw_os_error() {
        Some(20) => type_mismatch(rel, "directory", "non-directory component"),
        Some(ELOOP) => type_mismatch(rel, "directory", "symlink component"),
        _ => io_err(e, "open directory", rel),
    }
}

/// A collision-free staging name, mirroring `stagingPath`
/// (`src/durable.mjs:42-44`): `{label}-{pid:x}-{8 random bytes hex}.tmp`.
fn staging_name(label: &str) -> String {
    format!(
        "{label}-{:x}-{}.tmp",
        std::process::id(),
        random_suffix_hex()
    )
}

fn random_suffix_hex() -> String {
    let mut bytes = [0u8; 8];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(&mut bytes).is_ok() {
            return bytes.iter().map(|b| format!("{b:02x}")).collect();
        }
    }
    // Fallback: time xor a process-wide counter. Collision-freedom still
    // holds via O_EXCL on create_staging; the randomness only needs to make
    // collisions rare, not secret.
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let value = nanos ^ COUNTER.fetch_add(1, Ordering::Relaxed).rotate_left(32);
    format!("{value:016x}")
}

/// A sink that feeds streamed bytes into a sha2 hasher.
struct HashSink<'a>(&'a mut sha2::Sha256);

impl Write for HashSink<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        use sha2::Digest;
        self.0.update(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
