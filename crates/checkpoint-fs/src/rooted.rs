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
use std::path::{Path, PathBuf};

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

use crate::backend::{DirEntryInfo, DirHandle, EntryKind, EntryMeta, HandleIdentity};
use crate::budget::ByteBudget;
use crate::error::{budget_exceeded, io as io_err, type_mismatch};
use crate::path::validate_rel_path;

/// Streaming read chunk: 64 KiB, the only allocation a streaming read ever
/// makes regardless of file size or budget (R4/B5).
const STREAM_CHUNK: usize = 64 * 1024;

/// Linux `ELOOP`: a terminal symlink met under `O_NOFOLLOW`.
#[cfg(target_os = "linux")]
const ELOOP: i32 = 40;

/// The mode mask applied to every chmod through this crate — the JS
/// `MODE_MASK = 0o7777` (`src/files-lane.mjs:357`). Masking happens HERE,
/// inside the fs layer, so no caller can set bits outside the checkpoint
/// mode vocabulary through [`RootedDir::chmod`] or
/// [`RootedDir::durable_write_with_mode`].
pub const MODE_MASK: u32 = 0o7777;

/// The result of a [`RootedDir::create_symlink`]: whether the link was
/// freshly created or replaced an existing entry (the unlink-for-replace
/// discipline — R-3, mirroring files-restore.mjs:1103-1104).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymlinkOutcome {
    /// No entry existed at the path; the link was created.
    Created,
    /// An existing file or symlink was unlinked AS THE THING IT WAS (a link
    /// unlinked as a link, never followed) and the link was created.
    Replaced { replaced: EntryKind },
}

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

/// A caller-supplied content expectation for a publication (Gate 2
/// writer-hardening BLOCKER 1): when carried on [`PublishOptions`], the
/// post-promote verification streams the published bytes THROUGH THE
/// NO-FOLLOW OPENED DESTINATION HANDLE under `budget` and refuses the
/// receipt (`fs/promote-unverified`, reason `"content"`) unless the
/// stream-hash equals `sha256_hex` (case-insensitive hex compare). A budget
/// breach refuses typed `fs/budget-exceeded` BEFORE reading past the limit
/// (the fstat size pre-check keeps a sparse oversized file from ever being
/// read). Production callers (checkpoint-store) supply the CAS digest they
/// intend to publish; `None` skips the leg.
#[derive(Debug, Clone, Copy)]
pub struct ContentExpectation<'r> {
    pub sha256_hex: &'r str,
    pub budget: ByteBudget,
}

/// Mirrors `durable.mjs`'s `fsync` option: `true` = atomicity + durability
/// (the store default), `false` = atomicity only (restore content writes,
/// `CONTENT_WRITE_FSYNC = false`).
///
/// The struct carries an OPTIONAL boundary observer (`on_boundary`,
/// GATE2-INTERFACES.md §Kill/pause seams): when set, it is invoked
/// synchronously with a boundary name at each authority-carrying step of
/// [`RootedDir::stage_publication`](RootedDir::stage_publication) /
/// [`StagedPublication::promote`] — exactly the five declared seam names:
/// `save:staging-created`, `save:staged-synced`, `save:parent-created`,
/// `save:promoted`, `save:dest-synced`. checkpoint-fs stays POLICY-FREE: it
/// never reads environment or decides what firing means; it only calls the
/// hook, synchronously, immediately after the named effect completes and
/// before anything further happens. Production passes `None` (the
/// `DURABLE`/`ATOMIC_ONLY` consts). The lifetime exists so the observer can
/// be a borrowed closure; every pre-existing use (`PublishOptions::DURABLE`)
/// continues to compile unchanged.
///
/// A second OPTIONAL field, `on_pre_promote`, is the TEST-ONLY fault/race
/// injection point for the post-promote verification guard (Gate 2
/// writer-hardening lane): it fires synchronously AFTER the destination
/// parent has been acquired and identity-witnessed (`save:parent-created`)
/// and BEFORE the promotion rename — exactly the window the verification
/// exists to defend, and a window no boundary observer covers. Production
/// never sets it (both consts carry `None`, and nothing else in this
/// workspace constructs `PublishOptions` literally); like `on_boundary`,
/// checkpoint-fs stays POLICY-FREE — it only calls the hook and never reads
/// environment or interprets what the hook did.
///
/// A third OPTIONAL field, `expected_content`, carries the
/// [`ContentExpectation`] for the post-promote CONTENT leg (BLOCKER 1):
/// `Some` makes [`StagedPublication::promote`] prove the published bytes
/// hash to the expected digest under the caller's role budget before any
/// receipt is issued. Production passes `None` where no expectation exists
/// and `Some` where the layer owns the intended digest.
#[derive(Clone, Copy)]
pub struct PublishOptions<'r> {
    pub fsync: bool,
    pub on_boundary: Option<&'r (dyn Fn(&str) + Send + Sync)>,
    /// Test-only race-injection hook between destination acquisition and
    /// the rename. Production: always `None`.
    pub on_pre_promote: Option<&'r (dyn Fn() + Send + Sync)>,
    /// Content-leg expectation for the post-promote verification
    /// (see [`ContentExpectation`]). Production: `None`, or `Some` with the
    /// layer's own intended digest.
    pub expected_content: Option<ContentExpectation<'r>>,
}

impl PublishOptions<'static> {
    pub const DURABLE: PublishOptions<'static> = PublishOptions {
        fsync: true,
        on_boundary: None,
        on_pre_promote: None,
        expected_content: None,
    };
    pub const ATOMIC_ONLY: PublishOptions<'static> = PublishOptions {
        fsync: false,
        on_boundary: None,
        on_pre_promote: None,
        expected_content: None,
    };
}

impl PublishOptions<'_> {
    /// Announce one publication boundary through the optional observer
    /// (synchronous, before any later effect; a missing observer is the
    /// production no-op).
    fn announce(&self, boundary: &str) {
        if let Some(on_boundary) = self.on_boundary {
            on_boundary(boundary);
        }
    }
}

/// A publication staged under the authority's tmp/ tree and not yet
/// promoted — the in-flight state of
/// [`RootedDir::stage_publication`](RootedDir::stage_publication).
///
/// The staged file is held by TWO handles, both pinned at creation:
/// the staging file's own fd (written + fsynced before this type exists)
/// and the tmp directory handle the staging NAME lives in. Every further
/// effect — promotion rename, failure sweep — resolves through one of those
/// held handles (`*at`-style relative operations), never through a path
/// string re-resolved against the ambient filesystem (R1/C2): renaming or
/// symlink-swapping `<root>/tmp` after staging cannot redirect or strand
/// the staged bytes.
///
/// Sweep-on-failure is structural (C7 / `cas.mjs:101-107`): if the holder
/// is dropped without a successful [`promote`](Self::promote) — an error
/// return, a panic, an early `?` anywhere upstream — [`Drop`] unlinks the
/// staging name THROUGH the pinned tmp handle. A successful promote marks
/// the name consumed first, so the sweep can never touch the published
/// inode.
pub struct StagedPublication<'r, D: DirHandle> {
    /// The root authority this staging was derived from; promotion
    /// re-derives the destination parent THROUGH it, so a caller cannot
    /// promote across authorities.
    root: &'r RootedDir<D>,
    /// The pinned directory holding the staging name (the walked tmp/
    /// inode, NOT the possibly-replaced `<root>/tmp` name).
    tmp_dir: D,
    /// The staging file's single-component name inside `tmp_dir`.
    staging: String,
    /// True while the staging name still exists in `tmp_dir`. Cleared by a
    /// successful promote (name consumed by the rename) and by the sweep.
    live: bool,
    /// The staged INODE's identity, witnessed by fstat on the staging fd at
    /// staging creation (Gate 2 writer-hardening BLOCKER 1) via
    /// [`crate::backend::file_identity`]. The post-promote verification's
    /// identity leg compares this against an fstat of the file AT THE
    /// PROMOTED NAME through a fresh authority walk: only when they match
    /// is the promoted name provably the staged inode and not a swapped-in
    /// impostor. `None` where the platform cannot witness an open file's
    /// identity (win32) — the visibility/directory legs still run there.
    staged_identity: Option<HandleIdentity>,
}

impl<D: DirHandle> Drop for StagedPublication<'_, D> {
    fn drop(&mut self) {
        if self.live {
            self.live = false;
            // Failure sweep THROUGH AUTHORITY (f): unlink relative to the
            // PINNED tmp handle. unlink takes the name, never a target
            // (C3), and cannot reach outside the witnessed tmp inode even
            // if `<root>/tmp` itself was renamed or re-linked mid-flight.
            // Best-effort exactly like `cas.mjs:91-107`: a sweep error must
            // not mask the operation's own outcome.
            let _ = self.tmp_dir.remove_file(OsStr::new(&self.staging));
        }
    }
}

impl<D: DirHandle> StagedPublication<'_, D> {
    /// The staging file's name inside the authority's tmp/ tree
    /// (`<label>-<pid hex>-<16 hex>.tmp`, `durable.mjs:42-44`).
    pub fn staging_name(&self) -> &str {
        &self.staging
    }

    /// Promote the staged file to `final_name` inside `dest_parent_rel`
    /// with CONTINUOUS authority (steps c–e of the publication lifecycle):
    ///
    /// - **c) destination-parent acquisition**: the parent chain is
    ///   created if absent ([`RootedDir::ensure_dir_all`]) and then
    ///   RE-DERIVED as a child-root chain through THIS staging's root
    ///   handle — every component opened no-follow ([`DirHandle::open_subdir`];
    ///   a symlink swapped in at any component fails typed
    ///   `fs/type-mismatch`, C3/A3) and identity-witnessed on open (R2,
    ///   forbidden-set checked). No precomputed `PathBuf` is trusted; the
    ///   only path string used is the validated component list itself.
    /// - **root binding witness (R2)**: before the effect, the root's
    ///   acquisition binding is revalidated
    ///   ([`RootedDir::revalidate_binding`]) — a store root renamed or
    ///   replaced after open refuses typed BEFORE anything moves.
    /// - **d) promotion**: a single *at()-style RELATIVE rename between
    ///   the two HELD handles — the pinned tmp dir and the freshly
    ///   acquired destination dir ([`DirHandle::rename`]). Both ends of
    ///   the rename resolve against pinned inodes, so neither the source
    ///   nor the target can be redirected by a concurrent swap (C7).
    /// - **post-promote verification (three legs)**: the rename alone does
    ///   not prove anything — a swap between rename and verification must
    ///   never earn a receipt. The destination parent is re-derived through
    ///   the root handle once more and, through that fresh witness:
    ///   1. "directory" — its identity is compared with the handle the
    ///      rename ran through (visibility at the address);
    ///   2. "identity" — the final name is opened NO-FOLLOW (a symlink
    ///      refuses ELOOP-shaped, its target never followed) and fstat'd;
    ///      where both sides are available it must BE the staged inode;
    ///   3. "content" — with a [`ContentExpectation`] present, the opened
    ///      handle is stream-hashed under the expectation's budget and
    ///      compared case-insensitively against the expected hex digest.
    ///
    ///   Any failure returns the typed refusal `fs/promote-unverified`
    ///   with detail `{"path","name","reason"}`, reason one of
    ///   identity|content|directory|absent (the caller gets NO receipt).
    ///   A budget breach refuses typed `fs/budget-exceeded` before reading.
    ///   The moved staging name is gone from tmp/ either way, so the Drop
    ///   sweep is a harmless ENOENT; the orphaned copy sits in a detached
    ///   inode the next GC pass reclaims.
    /// - **receipt guard (BLOCKER 2)**: after the destination-directory
    ///   fsync and the `save:dest-synced` boundary,
    ///   [`RootedDir::revalidate_binding`] runs ONE more time immediately
    ///   before [`PublishOutcome`] is returned; its refusal propagates
    ///   typed. This encodes the durability-vs-receipt asymmetry: bytes
    ///   may be published AND durable in a tree the root's name no longer
    ///   names — durable truth that is unreachable through the operator's
    ///   store path still refuses the RECEIPT (`fs/root-identity-changed`).
    /// - **e) destination-directory fsync** (R5): real fsync on POSIX;
    ///   win32 answers the honest `dir_synced: false` (the platform
    ///   backend's documented no-op) — no cfg here, the backend owns it.
    ///
    /// On ANY error the staged file is swept through authority (Drop) and
    /// the refusal propagates (`cas.mjs:101-107`).
    pub fn promote(
        mut self,
        dest_parent_rel: &str,
        final_name: &str,
        options: PublishOptions,
    ) -> Result<PublishOutcome, CheckpointError> {
        let result = self.promote_inner(dest_parent_rel, final_name, options);
        if result.is_ok() {
            // The rename consumed the staging name; Drop must not sweep.
            self.live = false;
        }
        // On Err, `live` stays set: Drop sweeps THROUGH AUTHORITY (f).
        result
    }

    fn promote_inner(
        &self,
        dest_parent_rel: &str,
        final_name: &str,
        options: PublishOptions,
    ) -> Result<PublishOutcome, CheckpointError> {
        // C5: both names validated before any syscall. An empty parent
        // names the ROOT ITSELF (e.g. `store.json` at the store top level);
        // validate_rel_path refuses empty strings, so the root case is
        // spelled explicitly rather than smuggled through validation.
        let components = if dest_parent_rel.is_empty() {
            Vec::new()
        } else {
            validate_rel_path(dest_parent_rel)?
        };
        validate_rel_path(final_name)?;

        // R2: revalidate the ROOT BINDING before the effect. Everything
        // below resolves through handles pinned at/below this root, so a
        // replaced root would otherwise silently redirect nothing — but it
        // WOULD strand the publish into a detached tree while the visible
        // store path holds different bytes. Refuse instead.
        self.root.revalidate_binding()?;

        // c) create the destination chain if absent, then acquire the
        // destination parent as a CHILD ROOT through the root handle:
        // every component opened no-follow and forbidden-checked (the
        // walk witnesses each opened handle's identity before descending).
        if !components.is_empty() {
            self.root.ensure_dir_all(dest_parent_rel)?;
        }
        let dest_dir = self
            .root
            .walk(&components, dest_parent_rel)?
            .ok_or_else(|| {
                io_err(
                    io::Error::from(io::ErrorKind::NotFound),
                    "open destination directory",
                    dest_parent_rel,
                )
            })?;
        let dest_identity = dest_dir
            .identity()
            .map_err(|e| io_err(e, "witness destination identity", dest_parent_rel))?;
        // The destination shard/parent is acquired, created if absent, and
        // identity-witnessed: the last point a death is recoverable as
        // "nothing was published".
        options.announce("save:parent-created");

        // TEST-ONLY race-injection point (see PublishOptions::on_pre_promote):
        // the exact window the post-promote verification below defends.
        // Production never sets the hook; this branch is a no-op there.
        if let Some(on_pre_promote) = options.on_pre_promote {
            on_pre_promote();
        }

        // d) ONE relative rename between two held handles (C7). If the
        // destination name was swapped to a symlink AFTER our walk, the
        // rename still lands IN THE WITNESSED DIRECTORY INODE (rename(2)
        // never follows the resolved target of a dirfd-relative path) —
        // nothing escapes, and the verification below catches the swap.
        self.tmp_dir
            .rename(OsStr::new(&self.staging), &dest_dir, OsStr::new(final_name))
            .map_err(|e| io_err(e, "promote", dest_parent_rel))?;
        // The rename is ATOMIC (POSIX): from here on the destination name
        // holds either nothing or the whole file — a death at this boundary
        // leaves whole, byte-verifiable bytes at their address.
        options.announce("save:promoted");

        // Post-promote verification (see method doc), THREE LEGS through
        // the freshly re-derived destination handle:
        //
        // 1. "directory" — the fresh walk's witnessed identity must equal
        //    the identity the rename ran through (the pre-existing
        //    visibility guard);
        // 2. "identity" — the final name is opened NO-FOLLOW through that
        //    same witness handle (a terminal symlink refuses ELOOP-shaped
        //    and is NEVER followed) and fstat'd; where both identities are
        //    available the file AT THE PROMOTED NAME must BE the staged
        //    inode ([`Self::staged_identity`]);
        // 3. "content" — when the caller supplied a
        //    [`ContentExpectation`], the opened destination handle is
        //    stream-hashed under the expectation's budget; a breach
        //    refuses typed `fs/budget-exceeded`, a digest mismatch refuses
        //    reason "content".
        //
        // Every leg failure earns the same typed refusal
        // (`fs/promote-unverified`) with a machine-readable `reason`
        // naming WHICH proof failed — never a success receipt.
        let witness = if components.is_empty() {
            self.root.root_handle_clone()?
        } else {
            self.root
                .walk(&components, dest_parent_rel)?
                .ok_or_else(|| {
                    io_err(
                        io::Error::from(io::ErrorKind::NotFound),
                        "re-derive destination directory",
                        dest_parent_rel,
                    )
                })?
        };
        let unverified = |reason: &'static str| {
            checkpoint_format::error::refusal(
                "fs/promote-unverified",
                format!(
                    "the promoted name {final_name:?} did not verify at its address \
                     through a fresh authority walk ({reason} leg): no receipt is issued"
                ),
                JsonObject::from([
                    ("path", JsonValue::from(dest_parent_rel)),
                    ("name", JsonValue::from(final_name)),
                    ("reason", JsonValue::from(reason)),
                ]),
            )
        };
        // Leg 1 — directory: the rename must be VISIBLE at its address.
        let now = witness
            .identity()
            .map_err(|e| io_err(e, "re-witness destination", dest_parent_rel))?;
        if now != dest_identity {
            return Err(unverified("directory"));
        }
        // Leg 2 — identity: the thing AT THE NAME must be the staged inode.
        // The open is NO-FOLLOW on the terminal component: a swapped-in
        // symlink fails ELOOP-shaped here and its target is never touched.
        let mut promoted = match witness.open_file(OsStr::new(final_name)) {
            Ok(file) => file,
            Err(e) if is_absent(&e) => return Err(unverified("absent")),
            Err(e) if nofollow_refused(&e) => return Err(unverified("identity")),
            Err(e) => return Err(io_err(e, "open promoted name", dest_parent_rel)),
        };
        let stat = promoted
            .metadata()
            .map_err(|e| io_err(e, "fstat promoted name", dest_parent_rel))?;
        if !stat.is_file() {
            return Err(unverified("identity"));
        }
        if let Some(staged_identity) = self.staged_identity {
            if let Some(now) = crate::backend::file_identity(&promoted)
                .map_err(|e| io_err(e, "witness promoted identity", dest_parent_rel))?
            {
                if now != staged_identity {
                    return Err(unverified("identity"));
                }
            }
        }
        // Leg 3 — content: the staged inode's BYTES are what the caller
        // meant to publish.
        if let Some(expectation) = options.expected_content {
            let digest =
                stream_hash_under_budget(&mut promoted, expectation.budget, dest_parent_rel)?;
            if !digest.eq_ignore_ascii_case(expectation.sha256_hex) {
                return Err(unverified("content"));
            }
        }

        // e) fsync the destination directory we renamed INTO (its handle
        // pins the inode regardless of later name games). POSIX: a real
        // barrier; win32: the backend returns the honest `false`.
        let dir_synced = if options.fsync {
            let synced = dest_dir
                .sync_dir()
                .map_err(|e| io_err(e, "sync dir", dest_parent_rel))?;
            // The destination-directory barrier has run (POSIX): a death at
            // this boundary is durability-equivalent to full success — only
            // the receipt never reached the caller.
            options.announce("save:dest-synced");
            synced
        } else {
            false
        };
        // Receipt guard, the LAST witness before Ok (Gate 2 writer-hardening
        // BLOCKER 2): revalidate the root's NAME binding once more,
        // immediately before issuing the receipt.
        //
        // Durability-vs-receipt asymmetry (documented): at this point the
        // bytes ARE published and — under `fsync: true` — DURABLE at their
        // address in whatever tree the pinned handles named. But if the
        // store root's NAME was swapped mid-flight, that tree is DETACHED
        // from the path the operator's store lives at: the truth is
        // unreachable through the store path. Durability of the bytes is
        // not transferable to a receipt for bytes the operator cannot
        // reach, so the receipt is refused typed
        // (`fs/root-identity-changed`) even though nothing needs redoing
        // inside the detached tree. The refusal propagates as-is.
        self.root.revalidate_binding()?;
        Ok(PublishOutcome { dir_synced })
    }

    /// Explicitly discard the staged file: unlink THROUGH AUTHORITY (the
    /// pinned tmp handle) and consume the holder. Errors are swallowed —
    /// discarding a vanished staging file is success.
    pub fn discard(mut self) {
        self.live = false;
        let _ = self.tmp_dir.remove_file(OsStr::new(&self.staging));
    }
}

/// A directory tree rooted at an opened handle, with its identity witnessed
/// at open time (R2).
pub struct RootedDir<D: DirHandle> {
    root: D,
    identity: HandleIdentity,
    /// Identities this authority must NEVER act through (Gate 1 sixth-audit
    /// BLOCKER 1): every directory handle opened by a component walk is
    /// re-witnessed and compared against this set BEFORE the operation's
    /// effect, so a renamed/swapped member is refused by INODE wherever its
    /// name now sits — no cached path prefix can go stale. Tiny by
    /// construction (callers register a handful of identities).
    forbidden: Vec<HandleIdentity>,
    /// The path this authority was ACQUIRED from, retained solely as a
    /// revalidation witness ([`Self::revalidate_binding`]): effects always
    /// run through the pinned handle chain, but a writer that must issue
    /// receipts for the tree AT ITS NAME needs to know when the name has
    /// stopped naming the witnessed inode. `None` for child-root
    /// authorities ([`Self::open_child_root`]), whose continuity is the
    /// parent handle chain and which have no independent name binding.
    acquired_from: Option<PathBuf>,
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
        Ok(RootedDir {
            root,
            identity,
            forbidden: Vec::new(),
            acquired_from: Some(path.to_path_buf()),
        })
    }

    /// The identity witnessed at open time (R2).
    pub fn identity(&self) -> HandleIdentity {
        self.identity
    }

    /// Register a forbidden identity (sixth-audit BLOCKER 1): from now on,
    /// every component walk this authority performs (`durable_write`,
    /// `ensure_dir_all`, `create_symlink`, `chmod`, `metadata`, reads)
    /// re-witnesses each opened directory handle's identity and refuses
    /// typed (`fs/forbidden-identity`) the moment the walk ENTERS a
    /// forbidden inode — before any effect. Enforcement lives in the
    /// effect's own traversal, so a directory RENAMED beneath this root
    /// mid-operation is still caught: the walk enters the inode regardless
    /// of what it is named now. Cost: one identity witness (fstat) per
    /// opened component, only while the set is non-empty.
    pub fn forbid_identity(&mut self, identity: HandleIdentity) {
        self.forbidden.push(identity);
    }

    /// Refuse when `dir`'s witnessed identity is forbidden (see
    /// [`Self::forbid_identity`]). Cheap path: an empty set costs one
    /// branch, no syscall.
    fn check_not_forbidden(&self, dir: &D, rel: &str) -> Result<(), CheckpointError> {
        if self.forbidden.is_empty() {
            return Ok(());
        }
        let identity = dir
            .identity()
            .map_err(|e| io_err(e, "witness component identity", rel))?;
        if self.forbidden.contains(&identity) {
            return Err(checkpoint_format::error::refusal(
                "fs/forbidden-identity",
                format!(
                    "refusing to act through {rel:?}: the walk entered a directory \
                     whose identity is forbidden for this authority"
                ),
                JsonObject::from([("path", JsonValue::from(rel))]),
            ));
        }
        Ok(())
    }

    /// Acquire a DIRECT child directory as a new rooted authority, entirely
    /// handle-relative: the named component is opened through
    /// [`DirHandle::open_subdir`] (no-follow on the name — a symlink swapped
    /// in at the name fails typed, never followed, C3/A3) and the child
    /// handle's identity is witnessed exactly as at [`RootedDir::open`]
    /// (R2). The returned `RootedDir` is bound to the child HANDLE, so it
    /// pins the witnessed inode: renaming or replacing the NAME afterwards
    /// cannot redirect anything the child authority does. This is the
    /// acquisition primitive for witnessed-empty destination authorities
    /// (FS-THREAT-MODEL §4.3) that must not re-resolve a path string between
    /// witness and use. `name` must be a single component. Absence surfaces
    /// as an `ENOENT`-coded error (C8), for callers that distinguish
    /// vanished from hostile.
    pub fn open_child_root(&self, name: &str) -> Result<RootedDir<D>, CheckpointError> {
        let components = validate_rel_path(name)?;
        if components.len() != 1 {
            return Err(checkpoint_format::error::refusal(
                "fs/path-invalid",
                format!("child root name {name:?} must be a single component"),
                JsonObject::from([("path", JsonValue::from(name))]),
            ));
        }
        let root = self
            .root
            .open_subdir(OsStr::new(&components[0]))
            .map_err(|e| open_subdir_err(e, name))?;
        let identity = root
            .identity()
            .map_err(|e| io_err(e, "witness child root identity", name))?;
        Ok(RootedDir {
            root,
            identity,
            forbidden: Vec::new(),
            acquired_from: None,
        })
    }

    /// Enumerate the root handle itself (the `read_dir(".")` a relative-path
    /// API cannot spell). Runs on the very handle this `RootedDir` is bound
    /// to, so an emptiness witness through it is a statement about the
    /// pinned inode, not about whatever a path would resolve to now (§4.3).
    pub fn root_entries(&self) -> Result<Vec<DirEntryInfo>, CheckpointError> {
        self.root
            .entries()
            .map_err(|e| io_err(e, "enumerate root", "<root>"))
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

    /// Revalidate the root's NAME BINDING (R2, the real §4 witness): re-open
    /// the acquisition path — the one ambient resolution this type still
    /// performs, and a pure READ (the reopened handle witnesses and is
    /// dropped; no effect ever runs through it) — and compare its identity
    /// with the one witnessed at [`RootedDir::open`]. A store root renamed
    /// away, replaced with a fresh directory, or re-linked to some OTHER
    /// inode after open refuses typed `fs/root-identity-changed`: without
    /// this, a writer holding only the pinned handle would keep issuing
    /// receipts for a tree its name no longer names. A re-open FAILURE is
    /// not silently read as "changed" — it propagates honestly (C8:
    /// cannot-tell is never collapsed), which still refuses any writer that
    /// calls this before its effects. Child-root authorities (no independent
    /// binding) are trivially continuous.
    pub fn revalidate_binding(&self) -> Result<(), CheckpointError> {
        let Some(path) = &self.acquired_from else {
            return Ok(());
        };
        let fresh = D::open_root(path)
            .map_err(|e| io_err(e, "revalidate root binding", &path.display().to_string()))?;
        let now = fresh
            .identity()
            .map_err(|e| io_err(e, "re-witness root binding", &path.display().to_string()))?;
        drop(fresh);
        if now != self.identity {
            return Err(checkpoint_format::error::refusal(
                "fs/root-identity-changed",
                format!(
                    "the path {:?} no longer names the directory witnessed at open \
                     (the store root was renamed, replaced, or re-linked)",
                    path.display().to_string()
                ),
                JsonObject::from([("path", JsonValue::from(path.display().to_string()))]),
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

    /// Read the target of the symlink at `rel`, VERBATIM and never resolved
    /// (the JS `readlink` arm, `src/files-lane.mjs:219-221`: links are
    /// recorded AS LINKS; a target escaping the root is data, not a path
    /// this authority follows — A5). Non-UTF-8 targets are decoded lossily
    /// (the JS string model has no lossy case to mirror). `Ok(None)` =
    /// absent. ADDITIVE for the Gate 2 CAPTURE lane.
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
    /// for the Gate 2 stable-capture protocol (GATE2-INTERFACES §FILES
    /// capture pins): capture must inspect the handle's identity/type/size,
    /// stream-hash, RE-inspect THE SAME HANDLE, and retry on divergence —
    /// which requires the handle, not a one-shot read. The type check
    /// happens twice (lstat before open, fstat on the returned handle,
    /// closing the check-to-use window, C4/A3); every component is opened
    /// no-follow (C3). `Ok(None)` = absent.
    ///
    /// ADDITIVE for the Gate 2 CAPTURE lane.
    pub fn open_regular_file(&self, rel: &str) -> Result<Option<std::fs::File>, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let (dir, last) = match self.walk_parent(&components, rel)? {
            Some(pair) => pair,
            None => return Ok(None),
        };
        match dir.symlink_metadata(OsStr::new(last)) {
            Ok(meta) => {
                if meta.kind != EntryKind::File {
                    return Err(type_mismatch(rel, "regular file", meta.kind.describe()));
                }
            }
            Err(e) if is_absent(&e) => return Ok(None),
            Err(e) => return Err(io_err(e, "inspect", rel)),
        }
        let file = match dir.open_file(OsStr::new(last)) {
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

    /// [`Self::read_dir`] under a cardinality budget (§8, the `dir-entries`
    /// role: the budget's `bytes` is an entry COUNT here). The enumeration
    /// itself is INCREMENTAL (sixth-audit BLOCKER 2): the backend stops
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
        dir.entries_limited(budget.bytes).map(Some).map_err(|e| {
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
    /// Each opened or freshly created component is forbidden-identity
    /// checked before the walk descends through it (BLOCKER 1).
    pub fn ensure_dir_all(&self, rel: &str) -> Result<(), CheckpointError> {
        let components = validate_rel_path(rel)?;
        let mut dir = self.root_handle_clone()?;
        for component in &components {
            let name = OsStr::new(component);
            match dir.open_subdir(name) {
                Ok(child) => {
                    self.check_not_forbidden(&child, rel)?;
                    dir = child;
                }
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
                    let child = dir.open_subdir(name).map_err(|e| open_subdir_err(e, rel))?;
                    // A component swapped in under the creation race lands
                    // here too: the re-opened child is identity-checked
                    // before anything descends through it.
                    self.check_not_forbidden(&child, rel)?;
                    dir = child;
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
        self.durable_write_inner(rel, bytes, None, options)
    }

    /// [`durable_write`](Self::durable_write) carrying the published file's
    /// permission bits: the mode (masked with [`MODE_MASK`]) is applied to
    /// the STAGING file's own fd — fchmod discipline — BEFORE the publish
    /// rename, so the rename publishes an already-moded inode. There is no
    /// post-rename chmod window for a hardlink swap onto the published name
    /// to swing onto some OTHER inode (Gate 1 sixth-audit follow-up A-F1:
    /// the write→chmod window could be raced onto a store blob's inode;
    /// applying the mode pre-publish removes the window, and the published
    /// bytes+mode are unchanged, so JS parity is preserved).
    pub fn durable_write_with_mode(
        &self,
        rel: &str,
        bytes: &[u8],
        mode: u32,
        options: PublishOptions,
    ) -> Result<PublishOutcome, CheckpointError> {
        self.durable_write_inner(rel, bytes, Some(mode), options)
    }

    fn durable_write_inner(
        &self,
        rel: &str,
        bytes: &[u8],
        mode: Option<u32>,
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
        let staging = staging_name("write")?;
        let staged = dir
            .create_staging(OsStr::new(&staging))
            .map_err(|e| io_err(e, "stage", rel))?;
        let result = finish_write(
            &dir,
            staged,
            &staging,
            final_name,
            bytes,
            options,
            // A-F1: the mode rides through to be fchmod'd onto the staging
            // INODE after the bytes land (a write strips setuid/setgid) and
            // before the publish rename.
            mode.map(|mode| mode & MODE_MASK),
            rel,
        );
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

    /// Stage bytes for a LATER cross-directory promotion, holding authority
    /// continuously until [`StagedPublication::promote`] or
    /// [`StagedPublication::discard`] — the tmp/-based lifecycle
    /// `BlobStore.putBytes` runs (`src/cas.mjs:86-109`), which
    /// [`Self::durable_write`]'s destination-local staging cannot spell:
    /// its rename is within ONE directory, while the CAS protocol stages in
    /// `<root>/tmp/` and promotes into `objects/<hh>/`.
    ///
    /// Authority argument of every step:
    ///
    /// - **binding witness (R2)**: the root's name binding is revalidated
    ///   before anything is created — a store root swapped after open
    ///   refuses typed instead of staging into a ghost tree.
    /// - **tmp acquisition (C2/C3)**: `tmp_rel` is validated (C5), created
    ///   if absent ([`Self::ensure_dir_all`]), then RE-DERIVED as a child
    ///   root through the root handle — every component opened no-follow,
    ///   so a `<root>/tmp` replaced by a symlink (to anywhere) fails typed
    ///   `fs/type-mismatch` BEFORE the create; staging never follows it.
    /// - **a) exclusive create**: [`DirHandle::create_staging`] —
    ///   O_CREAT|O_EXCL|O_NOFOLLOW relative to the PINNED tmp handle; a
    ///   link planted at the staging name fails rather than being written
    ///   through.
    /// - **b) staged-file fsync**: on the staging fd itself, while the
    ///   bytes are still private to tmp/ (`durable.mjs:79-81`; skipped
    ///   under `PublishOptions::ATOMIC_ONLY`, R5).
    /// - **f) failure sweep**: any post-create failure unlinks the staging
    ///   name THROUGH THE PINNED TMP HANDLE before returning; the returned
    ///   holder's [`Drop`](StagedPublication) keeps that guarantee for
    ///   every later failure path, including panics.
    pub fn stage_publication(
        &self,
        tmp_rel: &str,
        label: &str,
        bytes: &[u8],
        options: PublishOptions,
    ) -> Result<StagedPublication<'_, D>, CheckpointError> {
        let staging = staging_name(label)?;
        self.stage_named_publication(tmp_rel, &staging, bytes, options)
    }

    /// [`Self::stage_publication`] with a CALLER-SUPPLIED staging name —
    /// for authorities whose layer owns the staging-name vocabulary (the
    /// store mints `<label>-<pid>-<entropy>.tmp` names itself). The name
    /// must be a single validated component (C5); exclusivity still comes
    /// from the exclusive create, so a colliding name fails EEXIST-shaped
    /// rather than clobbering.
    pub fn stage_named_publication(
        &self,
        tmp_rel: &str,
        staging: &str,
        bytes: &[u8],
        options: PublishOptions,
    ) -> Result<StagedPublication<'_, D>, CheckpointError> {
        let components = validate_rel_path(tmp_rel)?;
        if validate_rel_path(staging)?.len() != 1 {
            return Err(checkpoint_format::error::refusal(
                "fs/path-invalid",
                format!("staging name {staging:?} must be a single component"),
                JsonObject::from([("path", JsonValue::from(staging))]),
            ));
        }
        // R2 binding witness before the first effect (the create below).
        self.revalidate_binding()?;
        // C2/C3: acquire the tmp directory through the root handle chain;
        // ensure_dir_all type-checks every component it opens no-follow.
        self.ensure_dir_all(tmp_rel)?;
        let tmp_dir = self.walk(&components, tmp_rel)?.ok_or_else(|| {
            io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "open staging directory",
                tmp_rel,
            )
        })?;
        // a) exclusive create through the pinned handle (no-follow).
        let mut staged = tmp_dir
            .create_staging(OsStr::new(staging))
            .map_err(|e| io_err(e, "stage", tmp_rel))?;
        options.announce("save:staging-created");
        // b) write + fsync on the staging fd, then witness the staging
        // INODE's identity through that same fd (BLOCKER 1: this is the
        // identity the post-promote verification compares against). Any
        // post-create failure is swept THROUGH AUTHORITY (f) before the
        // error propagates.
        let outcome = (|| -> Result<Option<HandleIdentity>, CheckpointError> {
            staged
                .write_all(bytes)
                .map_err(|e| io_err(e, "write staging", tmp_rel))?;
            if options.fsync {
                staged
                    .sync_all()
                    .map_err(|e| io_err(e, "fsync file", tmp_rel))?;
            }
            crate::backend::file_identity(&staged)
                .map_err(|e| io_err(e, "witness staged identity", tmp_rel))
        })();
        drop(staged);
        let staged_identity = match outcome {
            Ok(identity) => identity,
            Err(err) => {
                let _ = tmp_dir.remove_file(OsStr::new(staging));
                return Err(err);
            }
        };
        // The staged bytes are private to tmp/ and (under DURABLE) fsynced:
        // this is the last boundary before promotion begins.
        options.announce("save:staged-synced");
        Ok(StagedPublication {
            root: self,
            tmp_dir,
            staging: staging.to_string(),
            live: true,
            staged_identity,
        })
    }

    /// Create the symlink `rel` → `target` (R-3), under the materializer's
    /// effect discipline: this is the link effect of a reconciliation plan
    /// (`Effect::CreateLink`/`Effect::RewriteLink` in checkpoint-reconcile),
    /// mirroring the JS restore's `rm(force) + symlink(target, resolved)`
    /// (files-restore.mjs:1103-1104) without ever following anything.
    ///
    /// - The parent chain is walked component-by-component through opened
    ///   no-follow handles (C2/C3); a symlink in ANY parent component is a
    ///   typed `fs/type-mismatch` refusal — the effect never acts THROUGH a
    ///   symlinked parent.
    /// - `target` is stored VERBATIM and never resolved: links may point
    ///   anywhere, inside or outside the root (A5: only traversal is
    ///   contained; the link target is data, exactly like JS
    ///   `symlink(entry.target, resolved)`).
    /// - Unlink-for-replace: an existing file/symlink/special at `rel` is
    ///   removed AS THE THING IT IS — `unlink` takes the name, never the
    ///   target (files-restore.mjs:1041-1043) — then the link is created. A
    ///   DIRECTORY at `rel` is a typed refusal, never a recursive removal.
    /// - Races (A3): the lstat→unlink window is safe because unlink never
    ///   follows; the unlink→create window fails EEXIST-shaped if an
    ///   attacker plants a new entry — create never overwrites.
    ///
    /// Parent directories are NOT auto-created: the materializer's plan
    /// orders parent creation before link effects, and silently growing a
    /// chain a plan never named would widen the effect. An absent parent is
    /// a typed NotFound.
    pub fn create_symlink(
        &self,
        rel: &str,
        target: &str,
    ) -> Result<SymlinkOutcome, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let (dir, last) = self.walk_parent(&components, rel)?.ok_or_else(|| {
            io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "open link parent",
                rel,
            )
        })?;
        let name = OsStr::new(last);
        match dir.symlink_metadata(name) {
            Ok(meta) => {
                if meta.kind == EntryKind::Dir {
                    return Err(type_mismatch(
                        rel,
                        "file or symlink to replace",
                        "directory",
                    ));
                }
                dir.remove_file(name)
                    .map_err(|e| io_err(e, "unlink for replace", rel))?;
                dir.create_symlink(OsStr::new(target), name)
                    .map_err(|e| io_err(e, "create symlink", rel))?;
                Ok(SymlinkOutcome::Replaced {
                    replaced: meta.kind,
                })
            }
            Err(e) if is_absent(&e) => {
                dir.create_symlink(OsStr::new(target), name)
                    .map_err(|e| io_err(e, "create symlink", rel))?;
                Ok(SymlinkOutcome::Created)
            }
            Err(e) => Err(io_err(e, "inspect", rel)),
        }
    }

    /// Set the permission bits of the regular file at `rel`, masked with
    /// [`MODE_MASK`] (R-3; the materializer's `Effect::Chmod`, mirroring
    /// files-restore.mjs:1130,1146 `chmod(resolved, entry.mode & MODE_MASK)`).
    ///
    /// No-follow end to end: the parent walk refuses symlinked components,
    /// the terminal lstat refuses a symlink typed, and the backend applies
    /// the mode through a no-follow opened handle (fchmod discipline), so a
    /// file swapped for a symlink inside the check-to-use window fails typed
    /// instead of chmodding the link's target (A3). `Ok(None)` = absent
    /// (C8); a non-regular file is `fs/type-mismatch`.
    pub fn chmod(&self, rel: &str, mode: u32) -> Result<Option<()>, CheckpointError> {
        let components = validate_rel_path(rel)?;
        let (dir, last) = match self.walk_parent(&components, rel)? {
            Some(pair) => pair,
            None => return Ok(None),
        };
        let name = OsStr::new(last);
        match dir.symlink_metadata(name) {
            Ok(meta) => {
                if meta.kind != EntryKind::File {
                    return Err(type_mismatch(rel, "regular file", meta.kind.describe()));
                }
            }
            Err(e) if is_absent(&e) => return Ok(None),
            Err(e) => return Err(io_err(e, "inspect", rel)),
        }
        match dir.chmod(name, mode & MODE_MASK) {
            Ok(()) => Ok(Some(())),
            Err(e) if is_absent(&e) => Ok(None), // vanished since lstat (R3)
            Err(e) if nofollow_refused(&e) => {
                // Swapped to a symlink between lstat and open (A3):
                // contained by no-follow, reported typed.
                Err(type_mismatch(rel, "regular file", "symlink"))
            }
            Err(e) => Err(io_err(e, "chmod", rel)),
        }
    }

    /// Walk all `components` to a directory handle. `Ok(None)` = an
    /// intermediate is absent. Every opened component is checked against the
    /// forbidden-identity set BEFORE the walk descends through it (BLOCKER 1
    /// — enforcement lives here, in the traversal every effect funnels
    /// through; no separate preflight walk exists anywhere).
    fn walk(&self, components: &[String], rel: &str) -> Result<Option<D>, CheckpointError> {
        let mut dir = self.root_handle_clone()?;
        for component in components {
            match dir.open_subdir(OsStr::new(component)) {
                Ok(child) => {
                    self.check_not_forbidden(&child, rel)?;
                    dir = child;
                }
                Err(e) if is_absent(&e) => return Ok(None),
                Err(e) => return Err(open_subdir_err(e, rel)),
            }
        }
        Ok(Some(dir))
    }

    /// THE UNLINK EFFECT (the materializer's `Effect::Unlink`, mirroring
    /// files-restore.mjs:1041-1043): remove the entry at `rel` AS THE THING
    /// IT IS. A link is unlinked as a link — the name goes, the target
    /// stays; a special is removed as a special. A DIRECTORY is a typed
    /// refusal: this executor never removes trees recursively. The parent
    /// chain is walked no-follow through authority, so an ancestor swapped
    /// for a link refuses instead of unlinking somewhere else.
    pub fn remove_entry(&self, rel: &str) -> Result<(), CheckpointError> {
        let components = validate_rel_path(rel)?;
        let (dir, last) = self.walk_parent(&components, rel)?.ok_or_else(|| {
            io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "unlink parent",
                rel,
            )
        })?;
        let name = OsStr::new(last);
        match dir.symlink_metadata(name) {
            Ok(meta) => {
                if meta.kind == EntryKind::Dir {
                    return Err(type_mismatch(rel, "file or symlink to unlink", "directory"));
                }
                dir.remove_file(name).map_err(|e| io_err(e, "unlink", rel))
            }
            Err(e) if is_absent(&e) => Ok(()), // gone since verdict (R3)
            Err(e) => Err(io_err(e, "inspect", rel)),
        }
    }

    /// THE RMDIR EFFECT (files-restore.mjs husk pass): remove an EMPTY
    /// directory at `rel`. `remove_dir` cannot remove a non-empty tree —
    /// that kernel refusal IS the guard, so any unexpected survivor leaves
    /// the directory standing and surfaces here as its typed error.
    pub fn remove_empty_dir(&self, rel: &str) -> Result<(), CheckpointError> {
        let components = validate_rel_path(rel)?;
        let (dir, last) = self.walk_parent(&components, rel)?.ok_or_else(|| {
            io_err(
                io::Error::from(io::ErrorKind::NotFound),
                "rmdir parent",
                rel,
            )
        })?;
        dir.remove_dir(OsStr::new(last))
            .map_err(|e| io_err(e, "rmdir", rel))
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
/// A carried `mode` is fchmod'd onto the staging INODE through its own fd
/// after the bytes land (a write strips setuid/setgid bits) and BEFORE the
/// publish rename, so the mode travels with the inode and no post-rename
/// chmod window exists (A-F1).
#[allow(clippy::too_many_arguments)]
fn finish_write<D: DirHandle>(
    dir: &D,
    mut staged: std::fs::File,
    staging: &str,
    final_name: &str,
    bytes: &[u8],
    options: PublishOptions,
    mode: Option<u32>,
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
    if let Some(mode) = mode {
        chmod_staged_file(&staged, mode, rel)?;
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

/// fchmod an open staging file (A-F1): the mode lands on the staging INODE
/// through its own fd while the file is still the O_EXCL staging name, so
/// the publish rename ships an already-moded file and no post-rename chmod
/// window exists. Modes are unobservable on Windows (recover's mode arm is
/// `cfg(not(windows))` for the same reason) — a no-op there.
#[cfg(unix)]
fn chmod_staged_file(staged: &std::fs::File, mode: u32, rel: &str) -> Result<(), CheckpointError> {
    use std::os::unix::fs::PermissionsExt;
    staged
        .set_permissions(std::fs::Permissions::from_mode(mode))
        .map_err(|e| io_err(e, "chmod staging", rel))
}

/// The Windows shape of [`chmod_staged_file`]: modes are unobservable.
#[cfg(windows)]
fn chmod_staged_file(
    _staged: &std::fs::File,
    _mode: u32,
    _rel: &str,
) -> Result<(), CheckpointError> {
    Ok(())
}

fn is_absent(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound
}

/// The JS `toPosix` (`src/files-lane.mjs:141-143`): separators to `/`.
/// On Unix nothing changes; win32's `\` becomes `/`.
fn posix_slashed(p: &Path) -> String {
    let s = p.to_string_lossy();
    #[cfg(windows)]
    {
        s.replace('\\', "/")
    }
    #[cfg(not(windows))]
    {
        s.into_owned()
    }
}

/// A no-follow refusal from the platform: the terminal component turned out
/// to be a symlink/reparse point under a no-follow open (C3). ELOOP on
/// Linux; on Windows the backend maps the reparse-point NTSTATUS codes to a
/// single DOS code (`windows_impl::ERROR_CANT_RESOLVE_FILENAME`).
#[cfg(target_os = "linux")]
fn nofollow_refused(e: &io::Error) -> bool {
    e.raw_os_error() == Some(ELOOP)
}

/// The Windows shape of [`nofollow_refused`].
#[cfg(windows)]
fn nofollow_refused(e: &io::Error) -> bool {
    e.raw_os_error() == Some(crate::backend::windows_impl::ERROR_CANT_RESOLVE_FILENAME)
}

/// The fail-closed fallback shape of [`nofollow_refused`]: no certified
/// backend exists on this platform, so no refusal code can ever arise.
#[cfg(not(any(target_os = "linux", windows)))]
fn nofollow_refused(_e: &io::Error) -> bool {
    false
}

/// ENOTDIR from a walk step means a non-directory where a directory was
/// required; a no-follow refusal means a symlink met under no-follow. Both
/// are typed, never raw errnos to the caller (P4, C3). The Windows backend
/// maps its wrong-container-type statuses to `ERROR_DIRECTORY` (267).
fn open_subdir_err(e: io::Error, rel: &str) -> CheckpointError {
    #[cfg(target_os = "linux")]
    const WRONG_CONTAINER: i32 = 20; // ENOTDIR
    #[cfg(windows)]
    const WRONG_CONTAINER: i32 = crate::backend::windows_impl::ERROR_DIRECTORY;
    // Fail-closed fallback platform: no backend, so this code can never be
    // produced; a sentinel that no raw OS error carries.
    #[cfg(not(any(target_os = "linux", windows)))]
    const WRONG_CONTAINER: i32 = i32::MIN;
    if nofollow_refused(&e) {
        return type_mismatch(rel, "directory", "symlink component");
    }
    match e.raw_os_error() {
        Some(code) if code == WRONG_CONTAINER => {
            type_mismatch(rel, "directory", "non-directory component")
        }
        _ => io_err(e, "open directory", rel),
    }
}

/// A collision-free staging name, mirroring `stagingPath`
/// (`src/durable.mjs:42-44`): `{label}-{pid:x}-{8 random bytes hex}.tmp`.
///
/// Wave-1 hardening: the suffix is OS randomness via getrandom, failing
/// closed with a typed error — no /dev/urandom device dependency and no
/// deterministic fallback anywhere in the write path (the old time-xor-
/// counter fallback was a wave-1 review finding). Exclusivity itself still
/// rests on O_EXCL at create; randomness only keeps collisions rare.
fn staging_name(label: &str) -> Result<String, CheckpointError> {
    let mut bytes = [0u8; 8];
    getrandom::getrandom(&mut bytes).map_err(|e| {
        checkpoint_format::error::refusal(
            "random/entropy-unavailable",
            format!("OS entropy unavailable for a staging name: {e}"),
            JsonObject::from([(
                "reason",
                JsonValue::from(
                    "staging names require OS entropy; no deterministic fallback exists",
                ),
            )]),
        )
    })?;
    Ok(format!(
        "{label}-{:x}-{}.tmp",
        std::process::id(),
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ))
}

/// Stream-hash an OPENED file handle to sha256 hex under `budget` (the
/// post-promote verification's content leg): the size is measured on the
/// handle first, so an oversized file refuses `fs/budget-exceeded` BEFORE a
/// single byte is read; a file grown past the budget mid-stream refuses at
/// the breach. Returns the lowercase hex digest of exactly the bytes
/// streamed.
fn stream_hash_under_budget(
    file: &mut std::fs::File,
    budget: ByteBudget,
    rel: &str,
) -> Result<String, CheckpointError> {
    use sha2::Digest;
    let stat = file.metadata().map_err(|e| io_err(e, "fstat", rel))?;
    if stat.len() > budget.bytes {
        return Err(budget_exceeded(rel, budget.role, stat.len(), budget.bytes));
    }
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; STREAM_CHUNK];
    let mut total: u64 = 0;
    loop {
        let n = file.read(&mut buf).map_err(|e| io_err(e, "read", rel))?;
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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    //! Sixth-audit BLOCKER tests at the shared-abstraction level:
    //! forbidden-identity enforcement in the effect's own walk, and
    //! genuinely incremental bounded enumeration.

    use super::*;
    use crate::StdRootedDir;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "ckpt-fs-rooted-test-{label}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            TempDir(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A directory standing in for "the source store": real bytes that must
    /// never be touched through the output authority.
    fn victim_dir(parent: &Path, name: &str) -> PathBuf {
        let dir = parent.join(name);
        std::fs::create_dir_all(dir.join("objects")).unwrap();
        std::fs::write(dir.join("objects/blob"), b"source bytes").unwrap();
        dir
    }

    #[test]
    fn forbidden_identity_refuses_every_effect_by_inode_after_a_rename() {
        let base = TempDir::new("forbidden");
        let out_path = base.path().join("out");
        std::fs::create_dir(&out_path).unwrap();
        // The "store" starts OUTSIDE the output root.
        let store_path = victim_dir(base.path(), "store");
        let store_id = StdRootedDir::open(&store_path).unwrap().identity();

        let mut out = StdRootedDir::open(&out_path).unwrap();
        out.forbid_identity(store_id);

        // Mid-operation, the store is RENAMED beneath the output root at a
        // name a pending effect is about to use. No name-derived state can
        // know this; the walk must catch the INODE.
        let moved = out_path.join("victim");
        std::fs::rename(&store_path, &moved).unwrap();

        // File effect: durable_write funnels through ensure_dir_all + walk.
        let err = out
            .durable_write("victim/pwned.txt", b"x", PublishOptions::ATOMIC_ONLY)
            .unwrap_err();
        assert_eq!(err.code, "fs/forbidden-identity", "{err}");
        // Link effect: create_symlink funnels through walk_parent.
        let err = out.create_symlink("victim/link", "target").unwrap_err();
        assert_eq!(err.code, "fs/forbidden-identity", "{err}");
        // Directory creation: ensure_dir_all checks each opened component.
        let err = out.ensure_dir_all("victim/sub").unwrap_err();
        assert_eq!(err.code, "fs/forbidden-identity", "{err}");
        // Mode effect: chmod funnels through walk_parent.
        let err = out.chmod("victim/objects/blob", 0o644).unwrap_err();
        assert_eq!(err.code, "fs/forbidden-identity", "{err}");
        // Metadata/read walks refuse too.
        let err = out.metadata("victim/objects/blob").unwrap_err();
        assert_eq!(err.code, "fs/forbidden-identity", "{err}");

        // The store's bytes are untouched, and ordinary paths still work.
        assert_eq!(
            std::fs::read(moved.join("objects/blob")).unwrap(),
            b"source bytes"
        );
        out.durable_write("good/file.txt", b"ok", PublishOptions::ATOMIC_ONLY)
            .unwrap();
        assert_eq!(
            std::fs::read(out_path.join("good/file.txt")).unwrap(),
            b"ok"
        );
    }

    #[test]
    fn forbidden_identity_catches_a_deeper_component_not_just_the_first() {
        // The forbidden inode sits two components deep: the walk must check
        // EVERY opened directory handle, not only the first.
        let base = TempDir::new("forbidden-deep");
        let out_path = base.path().join("out");
        std::fs::create_dir_all(out_path.join("a")).unwrap();
        let store_path = victim_dir(base.path(), "store");
        let store_id = StdRootedDir::open(&store_path).unwrap().identity();
        std::fs::rename(&store_path, out_path.join("a/b")).unwrap();

        let mut out = StdRootedDir::open(&out_path).unwrap();
        out.forbid_identity(store_id);
        let err = out
            .durable_write("a/b/pwned.txt", b"x", PublishOptions::ATOMIC_ONLY)
            .unwrap_err();
        assert_eq!(err.code, "fs/forbidden-identity", "{err}");
    }

    #[test]
    fn bounded_enumeration_stops_reading_at_the_limit() {
        let base = TempDir::new("incremental");
        let dir = base.path().join("wide");
        std::fs::create_dir(&dir).unwrap();
        const TOTAL: u64 = 100;
        const LIMIT: u64 = 10;
        for index in 0..TOTAL {
            std::fs::write(dir.join(format!("f{index:03}")), b"x").unwrap();
        }
        let root = StdRootedDir::open(base.path()).unwrap();
        let budget = ByteBudget::custom("dir-entries", LIMIT);
        let before = crate::backend::std_impl::ENTRIES_LIMITED_READ
            .load(std::sync::atomic::Ordering::Relaxed);
        let err = root.read_dir_bounded("wide", budget).unwrap_err();
        let after = crate::backend::std_impl::ENTRIES_LIMITED_READ
            .load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(err.code, "fs/budget-exceeded", "{err}");
        // The incremental walk consumed AT MOST limit + 1 dirents — not the
        // directory's true 100. This is the memory-bound proof: the full
        // listing was never materialized.
        assert!(
            after - before <= LIMIT + 1,
            "read {} dirents for a limit of {LIMIT}",
            after - before
        );
        // At and below the limit, enumeration succeeds.
        let budget = ByteBudget::custom("dir-entries", TOTAL);
        let entries = root.read_dir_bounded("wide", budget).unwrap().unwrap();
        assert_eq!(entries.len() as u64, TOTAL);
    }

    #[test]
    fn write_with_mode_publishes_the_masked_mode_on_the_fresh_inode() {
        use std::os::unix::fs::PermissionsExt;
        let base = TempDir::new("write-with-mode");
        let root = StdRootedDir::open(base.path()).unwrap();
        // Bits outside MODE_MASK (here the 0o120000 file-type vocabulary) are
        // masked inside the fs layer; the published file carries 0o4755.
        root.durable_write_with_mode("a/b.txt", b"moded\n", 0o124755, PublishOptions::ATOMIC_ONLY)
            .unwrap();
        let published = base.path().join("a/b.txt");
        assert_eq!(std::fs::read(&published).unwrap(), b"moded\n");
        assert_eq!(
            std::fs::metadata(&published).unwrap().permissions().mode() & 0o7777,
            0o4755
        );
        // No mode: the file keeps the umask's mode (JS: mode arm skipped).
        root.durable_write("plain.txt", b"p", PublishOptions::ATOMIC_ONLY)
            .unwrap();
        let plain = std::fs::metadata(base.path().join("plain.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_ne!(plain, 0o4755, "a modeless write picked up the mode");
    }

    /// The full publication lifecycle at the primitive level: stage into a
    /// nested tmp/, promote across directories into objects/<hh>, dir-synced,
    /// nothing left behind.
    #[test]
    fn staged_publication_round_trips_across_directories() {
        let base = TempDir::new("stage-roundtrip");
        let root = StdRootedDir::open(base.path()).unwrap();
        let staged = root
            .stage_publication("tmp", "blob", b"published bytes", PublishOptions::DURABLE)
            .unwrap();
        assert!(staged.staging_name().ends_with(".tmp"));
        let outcome = staged
            .promote("objects/2c", "deadbeef", PublishOptions::DURABLE)
            .unwrap();
        assert!(outcome.dir_synced);
        assert_eq!(
            std::fs::read(base.path().join("objects/2c/deadbeef")).unwrap(),
            b"published bytes"
        );
        let tmp_leftovers: Vec<_> = std::fs::read_dir(base.path().join("tmp"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(tmp_leftovers.is_empty(), "{tmp_leftovers:?}");
    }

    /// Root swapped BETWEEN staging and promotion: the promotion refuses
    /// typed and the already-staged file is still swept THROUGH AUTHORITY
    /// (the pinned tmp handle of the ORIGINAL tree), leaving tmp/ empty.
    #[test]
    fn root_swapped_after_staging_refuses_promotion_and_sweeps() {
        let base = TempDir::new("stage-root-swap");
        let root_path = base.path().join("store");
        std::fs::create_dir(&root_path).unwrap();
        let root = StdRootedDir::open(&root_path).unwrap();

        let staged = root
            .stage_publication("tmp", "blob", b"in flight", PublishOptions::DURABLE)
            .unwrap();

        // Swap the root name for a fresh directory after staging.
        let moved = base.path().join("store-old");
        std::fs::rename(&root_path, &moved).unwrap();
        std::fs::create_dir(&root_path).unwrap();

        let err = staged
            .promote("objects/2c", "deadbeef", PublishOptions::DURABLE)
            .unwrap_err();
        assert_eq!(err.code, "fs/root-identity-changed", "{err}");

        // Swept THROUGH AUTHORITY: the DETACHED original tree's tmp/ is
        // empty even though its name no longer resolves there.
        let leftovers: Vec<_> = std::fs::read_dir(moved.join("tmp"))
            .expect("original tree's tmp exists")
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        // The replacement tree never saw anything either.
        assert!(!root_path.join("tmp").exists());
        assert!(!root_path.join("objects").exists());
    }

    /// An explicit [`StagedPublication::discard`] unlinks through authority.
    #[test]
    fn discard_sweeps_the_staged_file_through_authority() {
        let base = TempDir::new("stage-discard");
        let root = StdRootedDir::open(base.path()).unwrap();
        let staged = root
            .stage_publication("tmp", "blob", b"doomed", PublishOptions::DURABLE)
            .unwrap();
        staged.discard();
        let leftovers: Vec<_> = std::fs::read_dir(base.path().join("tmp"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// Dropping an unconsumed holder on an error path sweeps too (the
    /// panic/`?`-safety guarantee), including when tmp/ was renamed mid-flight:
    /// the sweep follows the PINNED inode, not the name.
    #[test]
    fn drop_on_error_path_sweeps_even_when_tmp_was_renamed() {
        let base = TempDir::new("stage-drop-rename");
        let root_path = base.path().join("store");
        std::fs::create_dir(&root_path).unwrap();
        let root = StdRootedDir::open(&root_path).unwrap();
        {
            let _staged = root
                .stage_publication("tmp", "blob", b"abandoned", PublishOptions::DURABLE)
                .unwrap();
            // Adversary renames tmp/ aside mid-flight; the holder keeps the
            // pinned handle.
            std::fs::rename(root_path.join("tmp"), root_path.join("tmp-moved")).unwrap();
        }
        let leftovers: Vec<_> = std::fs::read_dir(root_path.join("tmp-moved"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(
            leftovers.is_empty(),
            "sweep followed the pinned inode: {leftovers:?}"
        );
    }

    /// A destination parent swapped for a symlink before promotion refuses
    /// typed at the child-root walk — the promotion never follows it.
    #[cfg(target_os = "linux")]
    #[test]
    fn promotion_refuses_a_symlinked_destination_parent() {
        use std::os::unix::fs::symlink;

        let base = TempDir::new("stage-shard-link");
        let root = StdRootedDir::open(base.path()).unwrap();
        std::fs::create_dir(base.path().join("objects")).unwrap();
        let decoy = base.path().join("decoy");
        std::fs::create_dir(&decoy).unwrap();
        symlink(&decoy, base.path().join("objects/2c")).unwrap();

        let staged = root
            .stage_publication("tmp", "blob", b"never lands", PublishOptions::DURABLE)
            .unwrap();
        let err = staged
            .promote("objects/2c", "deadbeef", PublishOptions::DURABLE)
            .unwrap_err();
        assert_eq!(err.code, "fs/type-mismatch", "{err}");
        assert!(std::fs::read_dir(&decoy).unwrap().next().is_none());
        // And the refused staging file was swept.
        let leftovers: Vec<_> = std::fs::read_dir(base.path().join("tmp"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }
}
