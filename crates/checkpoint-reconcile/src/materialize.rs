//! Scratch materialization: writing a [`ReconcilePlan`] into an empty
//! scratch directory through checkpoint-fs `RootedDir` containment.
//!
//! This is the Gate-1 rehearsal half of the restore executor
//! (`src/files-restore.mjs` `executeRestoreFiles`): the same
//! write discipline (resolve-for-write, rename-over publish, never follow a
//! link), applied inside a directory the authority minted and witnessed, so a
//! proof rehearsal can never touch a byte outside the scratch.
//!
//! # Authority
//!
//! [`ScratchMaterializeAuthority`] is minted only by acquisition: either
//! [`ScratchMaterializeAuthority::from_directory`] over a directory that must
//! already be empty, or [`ScratchMaterializeAuthority::create_fresh`], which
//! creates a fresh uniquely-named child. The constructor is private; there is
//! no way to obtain an authority over a directory whose emptiness was not
//! witnessed at acquisition. Emptiness is re-checked at materialize time
//! (FS-THREAT-MODEL §4.3: acquisition pins, use re-validates).
//!
//! # Discipline carried over from the JS executor
//!
//! - Content writes publish rename-over with `PublishOptions::ATOMIC_ONLY`,
//!   mirroring `CONTENT_WRITE_FSYNC = false`
//!   (`src/files-restore.mjs:305`): restore content writes are
//!   atomic but not individually fsync'd.
//! - A blob whose bytes do not hash back to its content address is never
//!   written — the materializer fails the entry and stops, mirroring the
//!   store's never-serve-corrupt law (`cas/corrupt-object`) and the prove
//!   verb's stop-on-first-failure (`prove/restore-refused`,
//!   `src/prove-verb.mjs`).
//! - Deletes in the plan are answered `AlreadyAbsent` when the entry is
//!   absent (the common case: the scratch started empty) and refused as
//!   unsupported otherwise — checkpoint-fs exposes no public delete
//!   primitive in Gate 1, and a fresh scratch has nothing to delete.
//! - Links are created through `RootedDir::create_symlink`: the target is
//!   stored verbatim and never resolved (A5), an existing file/link/special
//!   is unlinked AS THE THING IT IS and replaced
//!   (`files-restore.mjs:1102-1104` `rm force` + `symlink(target, resolved)`;
//!   unlink-as-the-thing-it-is at `:1041-1043`), and a directory at the link
//!   path is a typed refusal, never a recursive removal. A link failure
//!   stops the run, exactly as `restore/link-unwritable` stops the JS
//!   restore.
//! - Modes on FRESH writes are applied by `RootedDir::durable_write_with_mode`:
//!   the claimed mode is fchmod'd onto the STAGING fd after the bytes land
//!   and BEFORE the publish rename, so no post-rename chmod window exists
//!   for a hardlink swap onto the published name to swing the chmod onto
//!   some other inode — the store a prove rehearsal reads from stays
//!   read-only even against a concurrently manipulated `--into` directory
//!   (Gate 1 seventh-audit seam 1; the same fix recover took at d27867e6).
//!   Standalone planned `Chmod` effects — a mode repair on an entry the
//!   plan did not write — go through `RootedDir::chmod` (no-follow end to
//!   end, masked with `MODE_MASK` inside the fs layer,
//!   `files-restore.mjs:1130`). On platforms without POSIX modes
//!   (`MODE_OBSERVABLE = false`) the JS skips chmod entirely; the
//!   materializer does the same under `MaterializeOptions::mode_observable`
//!   and the outcomes say what actually happened, never what was requested.
//!
//! # Execution order
//!
//! The JS executor runs one write pass in manifest order and gets away with
//! it because `resolveForWrite` mkdirs parents recursively
//! (`files-restore.mjs:229`). checkpoint-fs `create_symlink` deliberately
//! does NOT auto-create parents — silently growing a chain a plan never
//! named would widen the effect — so this materializer executes in three
//! passes, each in plan order:
//!
//! 1. file writes and deletes (a write auto-creates its parent chain inside
//!    `durable_write`, exactly as JS `resolveForWrite` does);
//! 2. link effects — every parent a plan can create now exists;
//! 3. chmod effects — every file a plan can write now exists.
//!
//! A link whose parent NO effect creates fails typed (`ENOENT`) rather than
//! conjuring directories; a chmod of an absent path is `ChmodSkipped`
//! (C8), not a failure. Stop-on-first-failure holds across the whole
//! sequence; the report keeps one outcome per effect, in PLAN order.

use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::{error, sha256_hex, CheckpointError, ContentHash, JsonObject, JsonValue};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::{HandleIdentity, PublishOptions, RootedDir, SymlinkOutcome, MODE_MASK};

use crate::plan::{Effect, ReconcilePlan};

/// Default per-blob read cap, equal to `checkpoint_cas::MAX_READ_BYTES`
/// (256 MiB — `rust-campaign/archaeology/laws.md` bounds #1).
const DEFAULT_MAX_BLOB_BYTES: u64 = 256 * 1024 * 1024;

/// Read access to the blob store the plan's hashes address.
///
/// Implemented for `&checkpoint_cas::BlobReader`; tests implement it over
/// in-memory maps.
pub trait BlobSource {
    fn read_blob(&self, hash: &ContentHash) -> Result<Vec<u8>, CheckpointError>;
}

impl BlobSource for &checkpoint_cas::BlobReader {
    fn read_blob(&self, hash: &ContentHash) -> Result<Vec<u8>, CheckpointError> {
        checkpoint_cas::BlobReader::read_bytes(self, hash)
    }
}

/// Knobs on scratch materialization. `scratch_materialize` uses
/// `MaterializeOptions::default()`; the `_with_options` variant exists so
/// tests can shrink the blob cap without building 256 MiB fixtures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaterializeOptions {
    pub max_blob_bytes: u64,
    /// Whether this platform observes POSIX modes (`MODE_OBSERVABLE`,
    /// `src/files-lane.mjs:366`). When false, fresh-write chmods are skipped
    /// entirely — the JS executor's `if (Number.isInteger(entry.mode) &&
    /// MODE_OBSERVABLE)` gate (`files-restore.mjs:1145`) — and
    /// `Written::mode_applied` stays `None`, so the report says what
    /// actually happened. Defaults to `!cfg!(windows)`.
    pub mode_observable: bool,
}

impl Default for MaterializeOptions {
    fn default() -> Self {
        Self {
            max_blob_bytes: DEFAULT_MAX_BLOB_BYTES,
            mode_observable: !cfg!(windows),
        }
    }
}

/// Authority to materialize into one witnessed-empty scratch directory.
///
/// Constructed only by [`Self::from_directory`] / [`Self::create_fresh`];
/// fields are private so no caller can forge an authority over a directory
/// whose emptiness was not witnessed.
pub struct ScratchMaterializeAuthority<D: DirHandle> {
    parent: RootedDir<D>,
    /// Name of the scratch directory inside `parent`.
    name: String,
    /// Identity of the parent handle, witnessed at acquisition.
    identity: HandleIdentity,
}

impl<D: DirHandle> ScratchMaterializeAuthority<D> {
    /// Acquire authority over the existing directory `parent/name`.
    ///
    /// The directory must exist and enumerate empty; a non-empty scratch is
    /// refused `reconcile/scratch-not-empty` (mirroring
    /// `prove/target-not-empty`, `src/prove-verb.mjs:226`).
    pub fn from_directory(parent: RootedDir<D>, name: &str) -> Result<Self, CheckpointError> {
        checkpoint_fs::validate_rel_path(name)?;
        let identity = parent.identity();
        match parent.read_dir(name)? {
            None => {
                // Absent: create it, then it is empty by construction.
                parent.ensure_dir_all(name)?;
            }
            Some(entries) => {
                if !entries.is_empty() {
                    return Err(scratch_not_empty(name, &entries));
                }
            }
        }
        Ok(Self {
            parent,
            name: name.to_string(),
            identity,
        })
    }

    /// Create a fresh, uniquely-named scratch directory under `parent` and
    /// acquire authority over it. The name is
    /// `{prefix}-{pid}-{16 lowercase hex}`; the loop re-tries on collision.
    pub fn create_fresh(
        parent: RootedDir<D>,
        prefix: &str,
    ) -> Result<(String, Self), CheckpointError> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        checkpoint_fs::validate_rel_path(prefix)?;
        let identity = parent.identity();
        loop {
            let candidate = format!(
                "{prefix}-{:x}-{:016x}",
                std::process::id(),
                fresh_entropy(&COUNTER)
            );
            if parent.metadata(&candidate)?.is_some() {
                continue;
            }
            parent.ensure_dir_all(&candidate)?;
            return Ok((
                candidate.clone(),
                Self {
                    parent,
                    name: candidate,
                    identity,
                },
            ));
        }
    }

    /// The witnessed parent identity, for callers that audit authority.
    pub fn identity(&self) -> HandleIdentity {
        self.identity
    }

    /// The scratch directory name (relative to the parent root).
    pub fn name(&self) -> &str {
        &self.name
    }
}

fn fresh_entropy(counter: &AtomicU64) -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let tick = counter.fetch_add(1, Ordering::Relaxed);
    // xorshift mix; uniqueness within a process comes from the counter,
    // across processes from pid and nanos.
    let mut x = nanos ^ tick.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    x
}

fn scratch_not_empty(name: &str, entries: &[checkpoint_fs::DirEntryInfo]) -> CheckpointError {
    let sample: Vec<JsonValue> = entries
        .iter()
        .take(5)
        .map(|e| JsonValue::Str(e.name.to_string_lossy().into_owned()))
        .collect();
    error::refusal(
        "reconcile/scratch-not-empty",
        "scratch directory is not empty; refusing to materialize into it",
        JsonObject::from([
            ("scratch", JsonValue::Str(name.to_string())),
            ("holds", JsonValue::Array(sample)),
            ("held_count", JsonValue::Int(entries.len() as i64)),
        ]),
    )
}

/// Outcome of one planned effect under materialization.
#[derive(Debug)]
pub enum EntryOutcome {
    /// Bytes were written and published rename-over. `mode_applied` records
    /// the mode actually chmod'd onto the fresh file (`Some`, masked) or
    /// that no chmod ran (`None` — no claim, or modes unobservable on this
    /// platform). The report says what happened, not what was requested.
    Written {
        path: String,
        bytes: u64,
        sha256: String,
        expected_size: Option<u64>,
        expected_mode: Option<u32>,
        mode_applied: Option<u32>,
    },
    /// A planned delete found nothing to delete (expected in a fresh
    /// scratch).
    AlreadyAbsent { path: String },
    /// A link effect executed: `outcome` is the fs layer's own account —
    /// `Created`, or `Replaced { replaced }` naming the kind that was
    /// unlinked as-the-thing-it-was. `target` is stored verbatim (A5: never
    /// resolved, may point anywhere).
    Linked {
        path: String,
        target: String,
        outcome: SymlinkOutcome,
    },
    /// A chmod effect applied. `mode` is the masked mode actually set.
    Chmodded { path: String, mode: u32 },
    /// A chmod effect whose target was absent at materialize time (C8) —
    /// reported, not failed: the JS `lstat`-then-`chmod` sequence answers
    /// absence the same way in the scratch case.
    ChmodSkipped { path: String, reason: &'static str },
    /// The effect needs a primitive checkpoint-fs does not expose.
    /// **Currently produced by no effect in the vocabulary**: links and
    /// chmods execute since the fs layer grew `create_symlink`/`chmod`
    /// (commit ac2b5ef1), and a delete against a present entry is a
    /// `Failed` refusal, not an `Unsupported`. Retained for future effect
    /// kinds and for platforms where an effect genuinely cannot run.
    Unsupported {
        path: String,
        effect: &'static str,
        reason: &'static str,
    },
    /// The effect failed; materialization stopped here. Every later effect
    /// is `NotAttempted`.
    Failed {
        path: String,
        error: CheckpointError,
    },
    /// Never reached because an earlier effect failed.
    NotAttempted { path: String },
}

impl EntryOutcome {
    pub fn path(&self) -> &str {
        match self {
            Self::Written { path, .. }
            | Self::AlreadyAbsent { path }
            | Self::Linked { path, .. }
            | Self::Chmodded { path, .. }
            | Self::ChmodSkipped { path, .. }
            | Self::Unsupported { path, .. }
            | Self::Failed { path, .. }
            | Self::NotAttempted { path } => path,
        }
    }
}

/// The materialization report: one outcome per planned effect, in plan
/// order (execution order is the three passes documented at module level).
#[derive(Debug)]
pub struct MaterializeReport {
    /// Scratch directory name (relative to the authority's parent root).
    pub scratch: String,
    pub outcomes: Vec<EntryOutcome>,
    /// True when every effect reached its intended terminal state:
    /// `Written`, `AlreadyAbsent`, `Linked`, or `Chmodded`. `ChmodSkipped`
    /// does NOT count — the requested mode is not on the tree, and the
    /// honest answer to "did the plan land" is no.
    pub completed: bool,
}

/// Materialize `plan` into the authority's scratch, default options.
///
/// The pinned Gate-1 signature: plan, authority, blob source — nothing else.
pub fn scratch_materialize<D: DirHandle>(
    plan: &ReconcilePlan,
    authority: &ScratchMaterializeAuthority<D>,
    blob_source: impl BlobSource,
) -> Result<MaterializeReport, CheckpointError> {
    scratch_materialize_with_options(plan, authority, blob_source, MaterializeOptions::default())
}

/// Materialize with explicit options (tests shrink the blob cap here).
pub fn scratch_materialize_with_options<D: DirHandle>(
    plan: &ReconcilePlan,
    authority: &ScratchMaterializeAuthority<D>,
    blob_source: impl BlobSource,
    options: MaterializeOptions,
) -> Result<MaterializeReport, CheckpointError> {
    // §4.3: re-validate the acquisition before use.
    authority.parent.revalidate()?;
    if authority.parent.identity() != authority.identity {
        return Err(error::refusal(
            "reconcile/scratch-identity-changed",
            "the scratch parent handle no longer has the identity witnessed at acquisition",
            JsonObject::from([("scratch", JsonValue::Str(authority.name.clone()))]),
        ));
    }
    // Emptiness is an acquisition invariant; re-check it so a plant between
    // acquisition and use is a typed refusal, not a silent overwrite.
    match authority.parent.read_dir(&authority.name)? {
        None => {
            return Err(error::refusal(
                "reconcile/scratch-no-longer-empty",
                "the scratch directory vanished between acquisition and use",
                JsonObject::from([("scratch", JsonValue::Str(authority.name.clone()))]),
            ));
        }
        Some(entries) if !entries.is_empty() => {
            let mut err = scratch_not_empty(&authority.name, &entries);
            err.code = "reconcile/scratch-no-longer-empty";
            err.message =
                "scratch directory is no longer empty; refusing to materialize into it".to_string();
            return Err(err);
        }
        Some(_) => {}
    }

    let mut outcomes: Vec<Option<EntryOutcome>> = (0..plan.effects.len()).map(|_| None).collect();
    let mut stopped = false;

    // Execution order (module docs): file writes and deletes first (a write
    // auto-creates its parent chain inside durable_write, mirroring JS
    // resolveForWrite's recursive mkdir, files-restore.mjs:229), then links
    // (their parents now exist if any effect creates them), then chmods
    // (their files now exist). checkpoint-fs create_symlink does NOT
    // auto-create parents, so a single plan-order pass could strand a link
    // whose parent only a later-sorting file effect creates.
    let pass_rank = |effect: &Effect| match effect {
        Effect::CreateFile { .. } | Effect::WriteFile { .. } | Effect::Delete { .. } => 0,
        Effect::CreateLink { .. } | Effect::RewriteLink { .. } => 1,
        Effect::Chmod { .. } => 2,
    };
    let mut execution_order: Vec<usize> = (0..plan.effects.len()).collect();
    execution_order.sort_by_key(|&i| pass_rank(&plan.effects[i]));

    for index in execution_order {
        if stopped {
            outcomes[index] = Some(EntryOutcome::NotAttempted {
                path: plan.effects[index].path().to_string(),
            });
            continue;
        }

        let effect = &plan.effects[index];
        let outcome = match effect {
            Effect::Delete { path, .. } => {
                match authority.parent.metadata(&join(&authority.name, path))? {
                    None => EntryOutcome::AlreadyAbsent { path: path.clone() },
                    Some(_) => {
                        stopped = true;
                        EntryOutcome::Failed {
                            path: path.clone(),
                            error: error::refusal(
                                "reconcile/scratch-delete-unsupported",
                                "the plan asks to delete an entry present in the scratch; \
                                 checkpoint-fs exposes no delete primitive in Gate 1",
                                JsonObject::from([("path", JsonValue::Str(path.clone()))]),
                            ),
                        }
                    }
                }
            }
            Effect::Chmod { path, mode } => {
                // No-follow end to end; the fs layer masks with MODE_MASK
                // (files-restore.mjs:1130 chmod(resolved, entry.mode &
                // MODE_MASK)). Ok(None) = absent (C8) — skipped, not failed.
                match authority.parent.chmod(&join(&authority.name, path), *mode) {
                    Ok(Some(())) => EntryOutcome::Chmodded {
                        path: path.clone(),
                        mode: mode & MODE_MASK,
                    },
                    Ok(None) => EntryOutcome::ChmodSkipped {
                        path: path.clone(),
                        reason: "absent at materialize time",
                    },
                    Err(error) => {
                        stopped = true;
                        EntryOutcome::Failed {
                            path: path.clone(),
                            error,
                        }
                    }
                }
            }
            Effect::CreateLink { path, target } | Effect::RewriteLink { path, target, .. } => {
                // rm force + symlink(target, resolved), one typed call
                // (files-restore.mjs:1102-1104): the fs layer unlinks an
                // existing file/link/special AS THE THING IT IS
                // (:1041-1043), refuses a directory typed, stores the target
                // verbatim, and never creates parents. A failure stops the
                // run, as restore/link-unwritable stops the JS restore.
                match authority
                    .parent
                    .create_symlink(&join(&authority.name, path), target)
                {
                    Ok(outcome) => EntryOutcome::Linked {
                        path: path.clone(),
                        target: target.clone(),
                        outcome,
                    },
                    Err(error) => {
                        stopped = true;
                        EntryOutcome::Failed {
                            path: path.clone(),
                            error,
                        }
                    }
                }
            }
            Effect::CreateFile {
                path,
                hash,
                size,
                mode,
            }
            | Effect::WriteFile {
                path,
                hash,
                size,
                mode,
                ..
            } => match write_file(
                &authority.parent,
                &authority.name,
                path,
                hash.as_deref(),
                *size,
                *mode,
                &blob_source,
                options,
            ) {
                Ok(outcome) => outcome,
                Err((path, error)) => {
                    stopped = true;
                    EntryOutcome::Failed { path, error }
                }
            },
        };
        outcomes[index] = Some(outcome);
    }

    let outcomes: Vec<EntryOutcome> = outcomes.into_iter().flatten().collect();
    let completed = outcomes.iter().all(|o| {
        matches!(
            o,
            EntryOutcome::Written { .. }
                | EntryOutcome::AlreadyAbsent { .. }
                | EntryOutcome::Linked { .. }
                | EntryOutcome::Chmodded { .. }
        )
    });
    Ok(MaterializeReport {
        scratch: authority.name.clone(),
        outcomes,
        completed,
    })
}

/// Join scratch name and effect path into one root-relative path.
fn join(scratch: &str, rel: &str) -> String {
    format!("{scratch}/{rel}")
}

#[allow(clippy::too_many_arguments)]
fn write_file<D: DirHandle>(
    root: &RootedDir<D>,
    scratch: &str,
    path: &str,
    hash: Option<&str>,
    size: Option<u64>,
    mode: Option<u32>,
    blob_source: &impl BlobSource,
    options: MaterializeOptions,
) -> Result<EntryOutcome, (String, CheckpointError)> {
    let fail = |error: CheckpointError| (path.to_string(), error);

    // A file effect without a well-formed hash can never be written; the JS
    // executor discovers the same when `cas.read` is handed `undefined`
    // (files-restore.mjs write pass). Keep the cas/bad-hash spelling.
    let Some(hash) = hash else {
        return Err(fail(error::refusal(
            "cas/bad-hash",
            "not a sha256 hex address: undefined",
            JsonObject::from([("path", JsonValue::Str(path.to_string()))]),
        )));
    };
    let hash = ContentHash::new(hash).map_err(|mut e| {
        e.detail.set("path", JsonValue::Str(path.to_string()));
        (path.to_string(), e)
    })?;

    let bytes = blob_source.read_blob(&hash).map_err(fail)?;
    if bytes.len() as u64 > options.max_blob_bytes {
        return Err(fail(error::refusal(
            "reconcile/blob-too-large",
            "blob exceeds the materialization read cap",
            JsonObject::from([
                ("hash", JsonValue::Str(hash.as_str().to_string())),
                ("size", JsonValue::Int(bytes.len() as i64)),
                ("limit", JsonValue::Int(options.max_blob_bytes as i64)),
            ]),
        )));
    }
    // Never-serve-corrupt, applied at the scratch boundary: re-hash the bytes
    // and refuse before a single byte is staged.
    let actual = sha256_hex(&bytes);
    if actual != hash.as_str() {
        return Err(fail(error::integrity_error(
            "cas/corrupt-object",
            "object bytes do not hash to their content address",
            JsonObject::from([
                ("hash", JsonValue::Str(hash.as_str().to_string())),
                ("actual", JsonValue::Str(actual)),
                ("quarantined", JsonValue::Null),
            ]),
        )));
    }

    let rel = join(scratch, path);
    // A FRESH FILE IS BORN WITH THE UMASK'S MODE, NOT THE CHECKPOINT'S
    // (files-restore.mjs:1142-1146): when the manifest claims a mode and
    // this platform observes modes, the write is not finished until the
    // file carries the claim. The mode is fchmod'd onto the STAGING fd
    // before the publish rename (`durable_write_with_mode`) — there is NO
    // post-rename chmod window for a hardlink swap onto the published name
    // to swing onto a store blob's inode (Gate 1 seventh-audit seam 1; the
    // same fix recover took at d27867e6). Skipped entirely where modes are
    // unobservable, exactly as the JS `MODE_OBSERVABLE` gate.
    let mode_applied = match (mode, options.mode_observable) {
        (Some(mode), true) => {
            root.durable_write_with_mode(&rel, &bytes, mode, PublishOptions::ATOMIC_ONLY)
                .map_err(fail)?;
            Some(mode & MODE_MASK)
        }
        _ => {
            root.durable_write(&rel, &bytes, PublishOptions::ATOMIC_ONLY)
                .map_err(fail)?;
            None
        }
    };

    Ok(EntryOutcome::Written {
        path: path.to_string(),
        bytes: bytes.len() as u64,
        sha256: hash.as_str().to_string(),
        expected_size: size,
        expected_mode: mode,
        mode_applied,
    })
}
