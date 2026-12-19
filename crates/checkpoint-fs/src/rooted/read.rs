use std::ffi::OsStr;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use checkpoint_format::CheckpointError;

use crate::backend::{DirEntryInfo, DirHandle, EntryKind, EntryMeta};
use crate::budget::ByteBudget;
use crate::error::{budget_exceeded, io as io_err, type_mismatch};
use crate::path::{validate_child_name, validate_rel_path};

use super::{is_absent, nofollow_refused, posix_slashed, RootedDir, StreamOutcome, STREAM_CHUNK};

/// When to sync the held parent for an append that syncs its file.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AppendParentSync {
    /// A directory sync error leaves the original file contents intact.
    BeforeWrite,
    /// A directory sync error leaves the newly synced bytes in the file.
    AfterWrite,
    /// The caller will sync the parent separately.
    Deferred,
}

impl<D: DirHandle> RootedDir<D> {
    /// lstat-style metadata for `rel` without following a terminal symlink
    /// (C3). `Ok(None)` = absent.
    pub fn metadata(&self, rel: &str) -> Result<Option<EntryMeta>, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let (dir, last) = match self.walk_parent(&components, rel)? {
            Some(pair) => pair,
            None => return Ok(None),
        };
        #[cfg(feature = "test-dt-unknown")]
        if let Err(e) = crate::dt_unknown_test::before_metadata(rel) {
            if is_absent(&e) {
                return Ok(None);
            }
            return Err(io_err(e, "metadata", rel));
        }
        match dir.symlink_metadata(OsStr::new(last)) {
            Ok(meta) => Ok(Some(meta)),
            Err(e) if is_absent(&e) => Ok(None),
            Err(e) => Err(io_err(e, "metadata", rel)),
        }
    }

    /// Strong identity of the entry at `rel` through the held root, of any
    /// kind and without following a terminal link. `Ok(None)` = absent. An
    /// identity the volume cannot prove (none, or all zero) is an error.
    pub fn entry_file_id(&self, rel: &str) -> Result<Option<crate::FileId>, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let Some((dir, last)) = self.walk_parent(&components, rel)? else {
            return Ok(None);
        };
        match dir.entry_file_id(OsStr::new(last)) {
            Ok(id) => Ok(Some(id)),
            Err(e) if is_absent(&e) => Ok(None),
            Err(e) => Err(io_err(e, "entry identity", rel)),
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
            .map(|entries| Some(crate::rewrite_listing(entries)))
            .map_err(|e| io_err(e, "read_dir", rel))
    }

    /// [`Self::read_dir`] as one snapshot where the backend can take one
    /// ([`DirHandle::entries_whole`]); the flag says whether it did. Without
    /// one the listing is [`Self::read_dir`]'s, which a concurrent rename in
    /// the directory can split. `Ok(None)` = absent.
    pub fn read_dir_whole(
        &self,
        rel: &str,
    ) -> Result<Option<(Vec<DirEntryInfo>, bool)>, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let dir = match self.walk(&components, rel)? {
            Some(dir) => dir,
            None => return Ok(None),
        };
        if let Some(entries) = dir.entries_whole() {
            return Ok(Some((crate::rewrite_listing(entries), true)));
        }
        dir.entries()
            .map(|entries| Some((crate::rewrite_listing(entries), false)))
            .map_err(|e| io_err(e, "read_dir", rel))
    }

    /// Read the target of the symlink at `rel`, VERBATIM and never resolved
    /// (links are
    /// recorded AS LINKS; a target escaping the root is data, not a path
    /// this authority follows — A5). Non-UTF-8 targets are decoded lossily.
    /// `Ok(None)` = absent.
    pub fn symlink_target(&self, rel: &str) -> Result<Option<String>, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let (dir, last) = match self.walk_parent(&components, rel)? {
            Some(pair) => pair,
            None => return Ok(None),
        };
        match dir.read_link(OsStr::new(last)) {
            Ok(target) => Ok(Some(posix_slashed(&target))),
            Err(e) if is_absent(&e) => Ok(None), // vanished since classification (R3)
            Err(e) => Err(io_err(e, "readlink", rel)),
        }
    }

    /// Open the regular file at `rel` through the rooted authority and
    /// hand back the std handle itself. This is the acquisition primitive
    /// for the stable-capture protocol: capture must inspect the handle's identity/type/size,
    /// stream-hash, RE-inspect THE SAME HANDLE, and retry on divergence —
    /// which requires the handle, not a one-shot read. The type check
    /// happens twice (lstat before open, fstat on the returned handle,
    /// closing the check-to-use window, C4/A3); every component is opened
    /// no-follow (C3). `Ok(None)` = absent.
    pub fn open_regular_file(&self, rel: &str) -> Result<Option<std::fs::File>, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let Some((dir, last)) = self.walk_parent(&components, rel)? else {
            return Ok(None);
        };
        Self::open_regular_file_in(&dir, OsStr::new(last), rel, false)
    }

    /// Like [`Self::open_regular_file`], opened with write access so platforms
    /// whose file flush requires `GENERIC_WRITE` (Windows `FlushFileBuffers`)
    /// can flush an existing regular file through the held authority.
    pub fn open_regular_file_write(
        &self,
        rel: &str,
    ) -> Result<Option<std::fs::File>, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let Some((dir, last)) = self.walk_parent(&components, rel)? else {
            return Ok(None);
        };
        Self::open_regular_file_in(&dir, OsStr::new(last), rel, true)
    }

    /// Flush the regular file at `rel` durably to storage ONLY while it still
    /// denotes `expected_id`.
    ///
    /// On Windows, if the verified file carries `FILE_ATTRIBUTE_READONLY`,
    /// clears read-only through the verified handle, flushes via a verified
    /// write handle, and restores `FILE_ATTRIBUTE_READONLY` on that handle
    /// before returning — keeping the file in place at its canonical name.
    pub fn sync_regular_file_verified(
        &self,
        rel: &str,
        expected_id: crate::backend::FileId,
    ) -> Result<crate::backend::SyncVerified, CheckpointError> {
        let components = validate_rel_path(rel)?;
        self.revalidate_binding()?;
        let Some((dir, last)) = self.walk_parent(&components, rel)? else {
            return Ok(crate::backend::SyncVerified::IdentityChanged);
        };
        dir.sync_file_verified(OsStr::new(last), expected_id)
            .map_err(|e| {
                // Keep the OS's own words: a caller that refuses on this
                // (an unflushable verified pack) passes them on as the cause.
                let text = e.to_string();
                let mut error = io_err(e, "sync verified file", rel);
                error.message = format!("{}: {text}", error.message);
                error
            })
    }

    fn open_regular_file_in(
        dir: &D,
        name: &OsStr,
        rel: &str,
        write: bool,
    ) -> Result<Option<std::fs::File>, CheckpointError> {
        match dir.symlink_metadata(name) {
            Ok(meta) => {
                if meta.kind != EntryKind::File {
                    return Err(type_mismatch(rel, "regular file", meta.kind.describe()));
                }
            }
            Err(e) if is_absent(&e) => return Ok(None),
            Err(e) => return Err(io_err(e, "inspect", rel)),
        }
        let opened = if write {
            dir.open_file_write(name)
        } else {
            dir.open_file(name)
        };
        let file = match opened {
            Ok(file) => file,
            Err(e) if is_absent(&e) => return Ok(None), // vanished since lstat (R3)
            Err(e) if nofollow_refused(&e) => {
                // Swapped to a symlink between lstat and open (A3).
                return Err(type_mismatch(rel, "regular file", "symlink"));
            }
            Err(e) => return Err(io_err(e, "open", rel)),
        };
        let stat = file.metadata().map_err(|e| io_err(e, "fstat", rel))?;
        if !stat.is_file() {
            return Err(type_mismatch(rel, "regular file", "special file"));
        }
        Ok(Some(file))
    }

    /// Create a brand-new regular file at `rel` opened in append-only mode
    /// (`O_APPEND` on Unix, `FILE_APPEND_DATA` on Windows), exclusively and
    /// without following any link. Revalidates the root binding first; refuses
    /// `EEXIST` if the name already exists. The caller owns syncing both the
    /// returned handle and its parent directory (`sync_directory`).
    pub fn create_append_file(&self, rel: &str) -> Result<std::fs::File, CheckpointError> {
        self.revalidate_binding()?;
        let components = validate_rel_path(rel)?;
        let Some((dir, last)) = self.walk_parent(&components, rel)? else {
            return Err(io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "open append-file parent",
                rel,
            ));
        };
        dir.create_file_append(OsStr::new(last))
            .map_err(|e| io_err(e, "create append file", rel))
    }

    /// Check the same open and type rules as an append, without writing.
    pub fn check_append_target(&self, rel: &str) -> Result<(), CheckpointError> {
        let components = validate_rel_path(rel)?;
        if let Some((dir, last)) = self.walk_parent(&components, rel)? {
            if let Some(file) = Self::open_regular_file_in(&dir, OsStr::new(last), rel, true)? {
                check_append_links(&file, rel)?;
            }
        }
        Ok(())
    }

    /// Append through this root. The caller must serialize writers across the
    /// seek and write. An absent file is claimed exclusively and synced with
    /// its parent. `sync` also makes appends to an existing file durable.
    pub fn append_regular_file(
        &self,
        rel: &str,
        bytes: &[u8],
        sync: bool,
    ) -> Result<(), CheckpointError> {
        self.append_regular_file_with_parent_sync(rel, bytes, sync, AppendParentSync::BeforeWrite)
    }

    /// Append with an explicit parent sync order. A new or empty file is
    /// always synced. A write or file sync failure attempts to restore the
    /// original length before reporting the error.
    pub fn append_regular_file_with_parent_sync(
        &self,
        rel: &str,
        bytes: &[u8],
        sync: bool,
        parent_sync: AppendParentSync,
    ) -> Result<(), CheckpointError> {
        self.revalidate_binding()?;
        let components = validate_rel_path(rel)?;
        let Some((dir, last)) = self.walk_parent(&components, rel)? else {
            return Err(io_err(
                io::ErrorKind::NotFound.into(),
                "open append-file parent",
                rel,
            ));
        };
        let name = OsStr::new(last);
        let mut file = match Self::open_regular_file_in(&dir, name, rel, true)? {
            Some(file) => file,
            None => dir
                .create_staging(name)
                .map_err(|e| io_err(e, "create append file", rel))?,
        };
        check_append_links(&file, rel)?;
        let start = file
            .seek(SeekFrom::End(0))
            .map_err(|e| io_err(e, "seek to append", rel))?;
        let durable = sync || start == 0;
        if durable && parent_sync == AppendParentSync::BeforeWrite {
            crate::sync_parent_at(&dir, rel)
                .map_err(|e| io_err(e, "sync append-file parent", rel))?;
        }
        let written = crate::write_file_at(&mut file, bytes, rel)
            .map_err(|e| io_err(e, "append", rel))
            .and_then(|()| {
                if durable {
                    crate::sync_file_at(&file, rel).map_err(|e| io_err(e, "sync append", rel))?;
                }
                Ok(())
            });
        if written.is_err() {
            file.set_len(start)
                .map_err(|e| io_err(e, "roll back failed append", rel))?;
            if durable {
                crate::barriers::file();
                file.sync_all()
                    .map_err(|e| io_err(e, "sync append rollback", rel))?;
            }
        }
        written?;
        if durable && parent_sync == AppendParentSync::AfterWrite {
            crate::sync_parent_at(&dir, rel)
                .map_err(|e| io_err(e, "sync append-file parent", rel))?;
        }
        Ok(())
    }

    /// [`Self::read_dir`] under a cardinality budget (§8, the `dir-entries`
    /// role: the budget's `bytes` is an entry COUNT here). The enumeration
    /// itself is INCREMENTAL: the backend stops
    /// reading the moment a `(limit + 1)`-th entry shows up, so a hostile
    /// directory can never make the caller materialize a listing beyond the
    /// limit — the memory bound is real, not a check on an already-slurped
    /// vector. A listing past the limit is a typed `fs/budget-exceeded`
    /// refusal naming path/role/count/limit (B1). Enumerating past the
    /// limit reads no member bytes; the refusal is on the listing alone.
    pub fn read_dir_bounded(
        &self,
        rel: &str,
        budget: ByteBudget,
    ) -> Result<Option<Vec<DirEntryInfo>>, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let dir = match self.walk(&components, rel)? {
            Some(dir) => dir,
            None => return Ok(None),
        };
        dir.entries_limited(budget.bytes)
            .map(|entries| Some(crate::rewrite_listing(entries)))
            .map_err(|e| {
                if e.kind() == io::ErrorKind::QuotaExceeded {
                    // The walk stopped AT the boundary: `limit + 1` is the
                    // count actually observed, not the directory's true
                    // (unknown) cardinality.
                    budget_exceeded(rel, budget.role, budget.bytes + 1, budget.bytes)
                } else {
                    io_err(e, "read_dir", rel)
                }
            })
    }

    /// A fresh handle to the root directory, the starting point of a
    /// handle-relative walk ([`Self::walk_open_dir`], [`Self::walk_list`],
    /// [`Self::walk_metadata`], [`Self::walk_read_link`]).
    ///
    /// A walk that holds the directory handles it is standing in pays one
    /// `openat` per DIRECTORY and one `*at` call per entry, instead of
    /// re-opening every ancestor of every file it looks at. Every operation
    /// here is still no-follow on the terminal component and pinned to the
    /// handle it is given, so nothing resolves through a path string and a
    /// swapped ancestor cannot redirect it.
    pub fn walk_root(&self) -> Result<D, CheckpointError> {
        self.root_handle_clone()
    }

    /// Open the direct child directory `name` of `parent` (which is the
    /// directory at `rel` minus its last component), no-follow. `Ok(None)` =
    /// the entry vanished. Forbidden identities are refused exactly as in
    /// [`Self::read_dir`].
    pub fn walk_open_dir(
        &self,
        parent: &D,
        name: &str,
        rel: &str,
    ) -> Result<Option<D>, CheckpointError> {
        validate_walk_name(rel, name)?;
        self.open_walk_child(parent, name, rel)
    }

    /// Inspect a child directory named by a listing of the held `parent`.
    /// The native name must be a single component. It may be unsuitable for
    /// a portable checkpoint path. Descent is still no-follow and applies the
    /// rooted authority's mount and forbidden-identity checks.
    pub fn walk_open_listed_dir(
        &self,
        parent: &D,
        name: &str,
        rel: &str,
    ) -> Result<Option<D>, CheckpointError> {
        validate_listed_name(rel, name)?;
        self.open_walk_child(parent, name, rel)
    }

    fn open_walk_child(
        &self,
        parent: &D,
        name: &str,
        rel: &str,
    ) -> Result<Option<D>, CheckpointError> {
        // An authority told to refuse mount crossing observes that way too:
        // a late mount is not entered by a read any more than by a write.
        let opened = if self.no_cross_mounts {
            parent.open_subdir_no_xdev(OsStr::new(name))
        } else {
            parent.open_subdir(OsStr::new(name))
        };
        match opened {
            Ok(child) => {
                self.check_not_forbidden(&child, rel)?;
                Ok(Some(child))
            }
            Err(e) if is_absent(&e) => Ok(None),
            Err(e) if self.no_cross_mounts => Err(super::no_xdev_err(e, rel)),
            Err(e) => Err(super::open_subdir_err(e, rel)),
        }
    }

    /// [`Self::walk_open_dir`] that the kernel refuses to turn into a descent
    /// into a mount point: a child that is one fails `fs/mount-boundary`. A
    /// platform that cannot refuse (no `openat2`) opens it as
    /// [`Self::walk_open_dir`] does, and the caller's own mount table is the
    /// guard there.
    pub fn walk_open_dir_no_xdev(
        &self,
        parent: &D,
        name: &str,
        rel: &str,
    ) -> Result<Option<D>, CheckpointError> {
        validate_walk_name(rel, name)?;
        match parent.open_subdir_no_xdev(OsStr::new(name)) {
            Ok(child) => {
                self.check_not_forbidden(&child, rel)?;
                Ok(Some(child))
            }
            Err(e) if is_absent(&e) => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                self.walk_open_dir(parent, name, rel)
            }
            Err(e) => Err(super::no_xdev_err(e, rel)),
        }
    }

    /// Enumerate the directory `dir` (the one at `rel`) under a cardinality
    /// budget, incrementally, exactly as [`Self::read_dir_bounded`] does.
    /// The listing uses only the handle. `rel` describes it in errors.
    pub fn walk_list(
        &self,
        dir: &D,
        rel: &str,
        budget: ByteBudget,
    ) -> Result<Vec<DirEntryInfo>, CheckpointError> {
        dir.entries_limited(budget.bytes)
            .map(crate::rewrite_listing)
            .map_err(|e| {
                if e.kind() == io::ErrorKind::QuotaExceeded {
                    budget_exceeded(rel, budget.role, budget.bytes + 1, budget.bytes)
                } else {
                    io_err(e, "read_dir", rel)
                }
            })
    }

    /// lstat the direct child `name` of `dir`, without following a terminal
    /// symlink. `rel` is the child's full relative path (for errors).
    /// `Ok(None)` = absent.
    pub fn walk_metadata(
        &self,
        dir: &D,
        name: &str,
        rel: &str,
    ) -> Result<Option<EntryMeta>, CheckpointError> {
        validate_walk_name(rel, name)?;
        self.walk_child_metadata(dir, name, rel)
    }

    /// Inspect a name returned by a listing of the held `dir` without
    /// following links. Accepts a single native component, including names
    /// unsuitable for a portable checkpoint path.
    pub fn walk_listed_metadata(
        &self,
        dir: &D,
        name: &str,
        rel: &str,
    ) -> Result<Option<EntryMeta>, CheckpointError> {
        validate_listed_name(rel, name)?;
        self.walk_child_metadata(dir, name, rel)
    }

    fn walk_child_metadata(
        &self,
        dir: &D,
        name: &str,
        rel: &str,
    ) -> Result<Option<EntryMeta>, CheckpointError> {
        #[cfg(feature = "test-dt-unknown")]
        if let Err(e) = crate::dt_unknown_test::before_metadata(rel) {
            if is_absent(&e) {
                return Ok(None);
            }
            return Err(io_err(e, "metadata", rel));
        }
        match dir.symlink_metadata(OsStr::new(name)) {
            Ok(meta) => Ok(Some(meta)),
            Err(e) if is_absent(&e) => Ok(None),
            Err(e) => Err(io_err(e, "metadata", rel)),
        }
    }

    /// Read the target of the direct child symlink `name` of `dir`, verbatim,
    /// as [`Self::symlink_target`] does. `Ok(None)` = absent.
    pub fn walk_read_link(
        &self,
        dir: &D,
        name: &str,
        rel: &str,
    ) -> Result<Option<String>, CheckpointError> {
        validate_walk_name(rel, name)?;
        match dir.read_link(OsStr::new(name)) {
            Ok(target) => Ok(Some(posix_slashed(&target))),
            Err(e) if is_absent(&e) => Ok(None),
            Err(e) => Err(io_err(e, "readlink", rel)),
        }
    }

    /// Stream the regular file at `rel` into `sink` under `budget`.
    ///
    /// The type check and the size check happen on the opened handle
    /// (C4; the size is measured from the handle).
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
        use checkpoint_format::Sha256;
        let mut hasher = Sha256::new();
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
        self.stream_child(&dir, OsStr::new(last), rel, budget, sink)
    }

    /// [`Self::stream`] of the child `name` of the held `dir`. `rel` is said
    /// in errors.
    pub(super) fn stream_child(
        &self,
        dir: &D,
        name: &OsStr,
        rel: &str,
        budget: ByteBudget,
        sink: &mut dyn Write,
    ) -> Result<Option<StreamOutcome>, CheckpointError> {
        // Classify from lstat first so a FIFO/socket gets `fs/type-mismatch`
        // instead of a raw ENXIO; the open below re-verifies on the handle,
        // closing the check-to-use window (A3).
        match dir.symlink_metadata(name) {
            Ok(meta) => {
                if meta.kind != EntryKind::File {
                    return Err(type_mismatch(rel, "regular file", meta.kind.describe()));
                }
            }
            Err(e) if is_absent(&e) => return Ok(None),
            Err(e) => return Err(io_err(e, "inspect", rel)),
        }
        let mut file = match dir.open_file(name) {
            Ok(file) => file,
            Err(e) if is_absent(&e) => return Ok(None), // vanished since lstat (R3)
            Err(e) if nofollow_refused(&e) => {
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
            let n = read_chunk(&mut file, &mut buf).map_err(|e| io_err(e, "read", rel))?;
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

    /// How the filesystem holding this root compares and accepts names
    /// ([`DirHandle::name_semantics`], asked of the held root handle).
    pub fn name_semantics(&self) -> crate::backend::NameSemantics {
        self.root.name_semantics()
    }

    /// Whether subdirectories on this root's filesystem can carry independent
    /// per-directory case-folding flags (`FS_CASEFOLD_FL`).
    pub fn supports_per_dir_casefold(&self) -> bool {
        self.root.supports_per_dir_casefold()
    }

    /// Probe [`Self::name_semantics`] of the directory at `rel` without
    /// conflating absent/non-directory paths with unreadable errors.
    pub fn probe_dir_name_semantics(&self, rel: &str) -> crate::backend::DirSemanticsProbe {
        use crate::backend::DirSemanticsProbe;
        if rel.is_empty() {
            return DirSemanticsProbe::Dir(self.root.name_semantics());
        }
        let Ok(components) = validate_rel_path(rel) else {
            return DirSemanticsProbe::Unreadable;
        };
        match self.walk(&components, rel) {
            Ok(Some(dir)) => DirSemanticsProbe::Dir(dir.name_semantics()),
            Ok(None) => DirSemanticsProbe::NotDir,
            Err(error) if error.code == "fs/type-mismatch" => DirSemanticsProbe::NotDir,
            Err(error) if error.code == "fs/mount-boundary" => DirSemanticsProbe::MountBoundary,
            Err(_) => DirSemanticsProbe::Unreadable,
        }
    }

    /// Probe every directory from the root to `rel` (inclusive) in ONE walk
    /// through held handles: `visit` is called with the root (`""`) and then
    /// each directory below it, root-relative, and the walk stops when it
    /// returns true or at the first answer that is not a directory. Each
    /// step is the same no-follow, forbidden-checked (and, under
    /// [`Self::refuse_mount_crossing`], no-cross-mount) open as every other
    /// walk, and each directory is asked through the handle just opened, so
    /// nothing is probed across a mount, by a path that could have moved, or
    /// twice. A missing directory ends the chain with `NotDir`.
    pub fn probe_dir_chain(
        &self,
        rel: &str,
        visit: &mut dyn FnMut(&str, crate::backend::DirSemanticsProbe) -> bool,
    ) {
        use crate::backend::DirSemanticsProbe;
        if visit("", DirSemanticsProbe::Dir(self.root.name_semantics())) || rel.is_empty() {
            return;
        }
        let Ok(components) = validate_rel_path(rel) else {
            visit(rel, DirSemanticsProbe::Unreadable);
            return;
        };
        let Ok(mut dir) = self.root_handle_clone() else {
            visit("", DirSemanticsProbe::Unreadable);
            return;
        };
        let mut at = String::with_capacity(rel.len());
        for component in &components {
            if !at.is_empty() {
                at.push('/');
            }
            at.push_str(component);
            match self.open_dir_step(&dir, OsStr::new(component)) {
                Ok(child) => {
                    if self.check_not_forbidden(&child, &at).is_err() {
                        visit(&at, DirSemanticsProbe::Unreadable);
                        return;
                    }
                    if visit(&at, DirSemanticsProbe::Dir(child.name_semantics())) {
                        return;
                    }
                    dir = child;
                }
                Err(e) if is_absent(&e) => {
                    visit(&at, DirSemanticsProbe::NotDir);
                    return;
                }
                Err(e) => {
                    let probe = match self.step_err(e, &at).code {
                        "fs/type-mismatch" => DirSemanticsProbe::NotDir,
                        "fs/mount-boundary" => DirSemanticsProbe::MountBoundary,
                        _ => DirSemanticsProbe::Unreadable,
                    };
                    visit(&at, probe);
                    return;
                }
            }
        }
    }

    /// [`Self::name_semantics`] of the directory at `rel` (the root itself
    /// when empty), reached through the authority's no-follow walk. A
    /// directory that cannot be reached is judged by the strictest rules.
    pub fn dir_name_semantics(&self, rel: &str) -> crate::backend::NameSemantics {
        match self.probe_dir_name_semantics(rel) {
            crate::backend::DirSemanticsProbe::Dir(sem) => sem,
            _ => crate::backend::NameSemantics::STRICTEST,
        }
    }
}

fn check_append_links(file: &std::fs::File, rel: &str) -> Result<(), CheckpointError> {
    #[cfg(unix)]
    let links = {
        use std::os::unix::fs::MetadataExt;
        file.metadata()
            .map_err(|e| io_err(e, "fstat", rel))?
            .nlink()
    };
    #[cfg(windows)]
    let links = crate::backend::windows_impl::file_link_count(file)
        .map_err(|e| io_err(e, "read file link count", rel))?;
    if links != 1 {
        return Err(type_mismatch(
            rel,
            "singly linked regular file",
            "shared inode",
        ));
    }
    Ok(())
}

fn validate_walk_name(rel: &str, name: &str) -> Result<(), CheckpointError> {
    let parent_depth = rel.bytes().filter(|&byte| byte == b'/').count();
    validate_child_name(rel, name, parent_depth)
}

fn validate_listed_name(rel: &str, name: &str) -> Result<(), CheckpointError> {
    if Path::new(name).file_name() != Some(OsStr::new(name))
        || name.contains('\0')
        || (cfg!(windows) && name.contains(':'))
    {
        return Err(crate::error::path_invalid(rel, "expected one native name"));
    }
    Ok(())
}

fn read_chunk(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(buf) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

/// Stream-hash an OPENED file handle to sha256 hex under `budget` (the
/// post-promote verification's content leg): the size is measured on the
/// handle first, so an oversized file refuses `fs/budget-exceeded` BEFORE a
/// single byte is read; a file grown past the budget mid-stream refuses at
/// the breach. Returns the lowercase hex digest of exactly the bytes
/// streamed.
pub(super) fn stream_hash_under_budget(
    file: &mut std::fs::File,
    budget: ByteBudget,
    rel: &str,
) -> Result<String, CheckpointError> {
    use checkpoint_format::Sha256;
    let stat = file.metadata().map_err(|e| io_err(e, "fstat", rel))?;
    if stat.len() > budget.bytes {
        return Err(budget_exceeded(rel, budget.role, stat.len(), budget.bytes));
    }
    let mut hasher = Sha256::new();
    let mut buf = [0u8; STREAM_CHUNK];
    let mut total: u64 = 0;
    loop {
        let n = read_chunk(file, &mut buf).map_err(|e| io_err(e, "read", rel))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > budget.bytes {
            return Err(budget_exceeded(rel, budget.role, total, budget.bytes));
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest[..]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>())
}

/// A sink that feeds streamed bytes into the shared content hasher.
struct HashSink<'a>(&'a mut checkpoint_format::Sha256);
impl Write for HashSink<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn streaming_read_retries_interrupted_but_returns_other_errors() {
        struct ScriptedReader {
            interruptions: usize,
            result: io::Result<&'static [u8]>,
        }

        impl Read for ScriptedReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.interruptions > 0 {
                    self.interruptions -= 1;
                    return Err(io::ErrorKind::Interrupted.into());
                }
                match &mut self.result {
                    Ok(bytes) => bytes.read(buf),
                    Err(err) => Err(err.kind().into()),
                }
            }
        }

        let mut buf = [0; 8];
        let mut reader = ScriptedReader {
            interruptions: 2,
            result: Ok(b"ok"),
        };
        assert_eq!(read_chunk(&mut reader, &mut buf).unwrap(), 2);
        assert_eq!(&buf[..2], b"ok");

        let mut reader = ScriptedReader {
            interruptions: 1,
            result: Err(io::ErrorKind::PermissionDenied.into()),
        };
        let err = read_chunk(&mut reader, &mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }
}
