//! Scratch materialization: writing a [`ReconcilePlan`] into an empty
//! scratch directory through checkpoint-fs `RootedDir` containment.
//!
//! This is the rehearsal half of the restore executor, with the same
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
//! # Discipline shared with the restore executor
//!
//! - Content writes publish rename-over with `PublishOptions::ATOMIC_ONLY`,
//!   (`CONTENT_WRITE_FSYNC = false`): restore content writes are
//!   atomic but not individually fsync'd.
//! - A blob whose bytes do not hash back to its content address is never
//!   written — the materializer fails the entry and stops, mirroring the
//!   store's never-serve-corrupt law (`cas/corrupt-object`) and the prove
//!   verb's stop-on-first-failure (`prove/restore-refused`).
//! - Deletes in the plan are answered `AlreadyAbsent` when the entry is
//!   absent (the common case: the scratch started empty) and refused as
//!   unsupported otherwise — checkpoint-fs exposes no public delete
//!   primitive to this materializer, and a fresh scratch has nothing to
//!   delete.
//! - Links are created through `RootedDir::create_symlink`: the target is
//!   stored verbatim and never resolved (A5), an existing file/link/special
//!   is unlinked AS THE THING IT IS and replaced
//!   (`rm force` + `symlink(target, resolved)`;
//!   unlink-as-the-thing-it-is), and a directory at the link
//!   path is a typed refusal, never a recursive removal. A link failure
//!   stops the run, exactly as `restore/link-unwritable` stops a live
//!   restore.
//! - Modes on FRESH writes are applied by `RootedDir::durable_write_with_mode`:
//!   the claimed mode is fchmod'd onto the STAGING fd after the bytes land
//!   and BEFORE the publish rename, so no post-rename chmod window exists
//!   for a hardlink swap onto the published name to swing the chmod onto
//!   some other inode — the store a prove rehearsal reads from stays
//!   read-only even against a concurrently manipulated `--into` directory
//!   (the same fix checkpoint-recover took).
//!   Standalone planned `Chmod` effects — a mode repair on an entry the
//!   plan did not write — go through `RootedDir::chmod` (no-follow end to
//!   end, masked with `MODE_MASK` inside the fs layer,
//!   ). On platforms without POSIX modes
//!   (`MODE_OBSERVABLE = false`) chmod is skipped entirely; the
//!   materializer does the same under `MaterializeOptions::mode_observable`
//!   and the outcomes say what actually happened, never what was requested.
//!
//! # Execution order
//!
//! A single write pass in manifest order would get away with
//! it only where mkdir of parents is recursive;
//! checkpoint-fs `create_symlink` deliberately
//! does NOT auto-create parents — silently growing a chain a plan never
//! named would widen the effect — so this materializer executes in three
//! passes, each in plan order:
//!
//! 1. file writes and deletes (a write auto-creates its parent chain inside
//!    `durable_write`, as resolve-for-write does);
//! 2. link effects — each link's own parent chain is created first, inside
//!    the witnessed scratch, through the same no-follow `ensure_dir_all`
//!    walk file writes use (manifests record no directories, so a directory
//!    holding only links has no file effect to create it; the link's path
//!    names that chain, so creating it never widens the plan);
//! 3. chmod effects — every file a plan can write now exists.
//!
//! A chmod of an absent path is `ChmodSkipped` (C8), not a failure. Stop-on-first-failure holds across the whole
//! sequence; the report keeps one outcome per effect, in PLAN order.

use checkpoint_format::{error, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::{HandleIdentity, RootedDir, SymlinkOutcome};

use crate::engine::{
    apply_effect_internal, CoreOptions, EngineFailure, EngineOutcome as AppliedOutcome,
    MaterializeEffect, MODE_OBSERVABLE,
};
use crate::plan::{Effect, ReconcilePlan};

pub use crate::engine::{BlobSource, DEFAULT_MAX_BLOB_BYTES};

/// Knobs on scratch materialization. `scratch_materialize` uses
/// `MaterializeOptions::default()`; the `_with_options` variant exists so
/// tests can shrink the blob cap without building 256 MiB fixtures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaterializeOptions {
    pub max_blob_bytes: u64,
    /// Whether this platform observes POSIX modes (`MODE_OBSERVABLE`).
    /// When false, fresh-write chmods are skipped
    /// entirely — the gate is `if (Number.isInteger(entry.mode) &&
    /// MODE_OBSERVABLE)` gate — and
    /// `Written::mode_applied` stays `None`, so the report says what
    /// actually happened. Defaults to the engine's consolidated
    /// [`MODE_OBSERVABLE`] (`!cfg!(windows)`).
    pub mode_observable: bool,
}

impl Default for MaterializeOptions {
    fn default() -> Self {
        Self {
            max_blob_bytes: DEFAULT_MAX_BLOB_BYTES,
            mode_observable: MODE_OBSERVABLE,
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
    /// Held handle to the scratch directory itself, acquired no-follow at
    /// construction (`open_child_root` or `create_private_dir`).
    scratch: RootedDir<D>,
}

impl<D: DirHandle> ScratchMaterializeAuthority<D> {
    /// Acquire authority over the existing directory `parent/name`.
    ///
    /// The directory must exist and enumerate empty; a non-empty scratch is
    /// refused `reconcile/scratch-not-empty` (mirroring
    /// `prove/target-not-empty`).
    pub fn from_directory(parent: RootedDir<D>, name: &str) -> Result<Self, CheckpointError> {
        let components = checkpoint_fs::validate_rel_path(name)?;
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
        let mut scratch = parent.open_child_root(&components[0])?;
        for component in &components[1..] {
            scratch = scratch.open_child_root(component)?;
        }
        let entries = scratch.root_entries()?;
        if !entries.is_empty() {
            return Err(scratch_not_empty(name, &entries));
        }
        Ok(Self {
            parent,
            name: name.to_string(),
            identity,
            scratch,
        })
    }

    /// Create a fresh, uniquely-named, private (0700 on Unix) scratch
    /// directory under `parent` exclusively and acquire authority over it.
    /// The name is `{prefix}-{pid}-{16 lowercase hex}` (OS randomness via
    /// [`RootedDir::create_private_dir`]); the loop retries on `EEXIST`.
    pub fn create_fresh(
        parent: RootedDir<D>,
        prefix: &str,
    ) -> Result<(String, Self), CheckpointError> {
        let components = checkpoint_fs::validate_rel_path(prefix)?;
        if components.len() != 1 {
            return Err(checkpoint_fs::error::path_invalid(
                prefix,
                "scratch prefix must be a single component",
            ));
        }
        let identity = parent.identity();
        for _ in 0..64 {
            match parent.create_private_dir(prefix) {
                Ok((name, scratch)) => {
                    return Ok((
                        name.clone(),
                        Self {
                            parent,
                            name,
                            identity,
                            scratch,
                        },
                    ));
                }
                Err(err) if err.code == "EEXIST" => continue,
                Err(err) => return Err(err),
            }
        }
        let (name, scratch) = parent.create_private_dir(prefix)?;
        Ok((
            name.clone(),
            Self {
                parent,
                name,
                identity,
                scratch,
            },
        ))
    }

    /// The witnessed parent identity, for callers that audit authority.
    pub fn identity(&self) -> HandleIdentity {
        self.identity
    }

    /// The scratch directory name (relative to the parent root).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The held authority over the scratch directory itself, so callers
    /// (such as `prove` read-back) inspect the directory written into without
    /// reopening it by path.
    pub fn scratch(&self) -> &RootedDir<D> {
        &self.scratch
    }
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
    /// reported, not failed: the `lstat`-then-`chmod` sequence answers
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
/// The pinned signature: plan, authority, blob source — nothing else.
pub fn scratch_materialize<D: DirHandle>(
    plan: &ReconcilePlan,
    authority: &ScratchMaterializeAuthority<D>,
    blob_source: impl BlobSource,
) -> Result<MaterializeReport, CheckpointError> {
    scratch_materialize_with_options(plan, authority, blob_source, MaterializeOptions::default())
}

/// Materialize with explicit options (tests shrink the blob cap here).
/// Strictly sequential: one effect at a time, in execution order.
pub fn scratch_materialize_with_options<D: DirHandle>(
    plan: &ReconcilePlan,
    authority: &ScratchMaterializeAuthority<D>,
    blob_source: impl BlobSource,
    options: MaterializeOptions,
) -> Result<MaterializeReport, CheckpointError> {
    let core_options = core_options_of(options);
    materialize_driver(
        plan,
        authority,
        &|effect| apply_one(authority, &blob_source, &core_options, effect),
        &|effects| {
            let mut results = Vec::with_capacity(effects.len());
            let mut stopped = false;
            for effect in effects {
                if stopped {
                    results.push(None);
                    continue;
                }
                let outcome = apply_one(authority, &blob_source, &core_options, effect);
                stopped = matches!(outcome, EntryOutcome::Failed { .. });
                results.push(Some(outcome));
            }
            results
        },
    )
}

/// Materialize with a bounded pool of OS threads writing the FILE effects.
///
/// Observable behavior is the sequential path's: directories are created by
/// the file writes exactly as before, files land in the first pass, links
/// and modes follow in their own passes (a pass boundary is a barrier), and
/// the report carries one outcome per effect in PLAN order with identical
/// content. Stop-on-first-failure is preserved in the REPORT: every effect
/// after the lowest-positioned failure is reported `NotAttempted`, even if a
/// racing worker had already written it (a scratch is a throwaway tree; the
/// receipt, not the leftover bytes, is the contract). Falls back to the
/// sequential loop when `max_threads <= 1`, the batch is tiny, or a
/// pause/crash seam is armed (seams assume one effect at a time).
pub fn scratch_materialize_parallel<D, S>(
    plan: &ReconcilePlan,
    authority: &ScratchMaterializeAuthority<D>,
    blob_source: S,
    options: MaterializeOptions,
    max_threads: usize,
) -> Result<MaterializeReport, CheckpointError>
where
    D: DirHandle + Sync,
    S: BlobSource + Sync,
{
    let core_options = core_options_of(options);
    materialize_driver(
        plan,
        authority,
        &|effect| apply_one(authority, &blob_source, &core_options, effect),
        &|effects| {
            crate::engine::run_pool(effects, max_threads, |effect| {
                let outcome = apply_one(authority, &blob_source, &core_options, effect);
                let failed = matches!(outcome, EntryOutcome::Failed { .. });
                (outcome, failed)
            })
        },
    )
}

fn core_options_of(options: MaterializeOptions) -> CoreOptions {
    CoreOptions {
        max_blob_bytes: options.max_blob_bytes,
        mode_observable: options.mode_observable,
        content_fsync: false,
    }
}

/// Apply one engine effect at the scratch site and map it onto the report
/// vocabulary.
fn apply_one<D: DirHandle, S: ?Sized + BlobSource>(
    authority: &ScratchMaterializeAuthority<D>,
    source: &S,
    core_options: &CoreOptions,
    effect: &MaterializeEffect,
) -> EntryOutcome {
    into_entry_outcome(
        effect.path().to_string(),
        apply_effect_internal(&authority.scratch, "", source, core_options, effect),
    )
}

/// The three-pass driver shared by the sequential and parallel entry points.
/// `apply` runs ONE effect; `apply_batch` runs a run of independent file
/// publishes and returns one entry per input (`None` = not attempted, which
/// the runner guarantees only after a failure).
fn materialize_driver<D: DirHandle>(
    plan: &ReconcilePlan,
    authority: &ScratchMaterializeAuthority<D>,
    apply: &dyn Fn(&MaterializeEffect) -> EntryOutcome,
    apply_batch: &dyn Fn(&[MaterializeEffect]) -> Vec<Option<EntryOutcome>>,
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
    authority.scratch.revalidate()?;
    // Emptiness is an acquisition invariant; re-check it on the bound
    // scratch handle (and confirm the name still exists in the parent) so a
    // plant or deletion between acquisition and use is a typed refusal, not
    // a silent overwrite.
    if authority.parent.metadata(&authority.name)?.is_none() {
        return Err(error::refusal(
            "reconcile/scratch-no-longer-empty",
            "the scratch directory vanished between acquisition and use",
            JsonObject::from([("scratch", JsonValue::Str(authority.name.clone()))]),
        ));
    }
    let entries = authority.scratch.root_entries()?;
    if !entries.is_empty() {
        let mut err = scratch_not_empty(&authority.name, &entries);
        err.code = "reconcile/scratch-no-longer-empty";
        err.message =
            "scratch directory is no longer empty; refusing to materialize into it".to_string();
        return Err(err);
    }

    // THE ONE EFFECT ENGINE: every constructive effect below applies through
    // `crate::engine::apply_site_effect` at THIS sealed site — the same implementation the live
    // restore's write pass runs (the mechanical
    // same-symbol proof lives in checkpoint-verbs' shared_core_proof
    // suite). Scratch-only policy stays HERE: acquisition re-validation and
    // witnessed emptiness above, scratch delete prohibition below, three-pass
    // ordering and stop-on-first-failure semantics around the loop.
    let mut outcomes: Vec<Option<EntryOutcome>> = (0..plan.effects.len()).map(|_| None).collect();
    let mut stopped = false;

    // Execution order (module docs): file writes and deletes first (a write
    // auto-creates its parent chain inside durable_write, like
    // resolve-for-write's recursive mkdir), then links
    // (each creates its own parent chain first), then chmods (their files
    // now exist). checkpoint-fs create_symlink does NOT auto-create
    // parents, so the link arm below creates the chain the link's path
    // names before publishing it.
    let pass_rank = |effect: &Effect| match effect {
        Effect::CreateFile { .. } | Effect::WriteFile { .. } | Effect::Delete { .. } => 0,
        Effect::CreateLink { .. } | Effect::RewriteLink { .. } => 1,
        Effect::Chmod { .. } => 2,
    };
    let mut execution_order: Vec<usize> = (0..plan.effects.len()).collect();
    execution_order.sort_by_key(|&i| pass_rank(&plan.effects[i]));

    let mut cursor = 0;
    while cursor < execution_order.len() {
        let index = execution_order[cursor];

        // A maximal run of consecutive file writes is one batch: the runner
        // may execute it concurrently. Deletes, links and chmods stay
        // one-at-a-time barriers, so every ordering rule above still holds.
        if file_effect(&plan.effects[index]).is_some() {
            let mut batch: Vec<usize> = Vec::new();
            let mut effects: Vec<MaterializeEffect> = Vec::new();
            while let Some(&i) = execution_order.get(cursor) {
                let Some(effect) = file_effect(&plan.effects[i]) else {
                    break;
                };
                batch.push(i);
                effects.push(effect);
                cursor += 1;
            }
            if stopped {
                for &i in &batch {
                    outcomes[i] = Some(EntryOutcome::NotAttempted {
                        path: plan.effects[i].path().to_string(),
                    });
                }
                continue;
            }
            let results = apply_batch(&effects);
            for (&i, result) in batch.iter().zip(results) {
                outcomes[i] = Some(match result {
                    Some(outcome) => {
                        if matches!(outcome, EntryOutcome::Failed { .. }) {
                            stopped = true;
                        }
                        outcome
                    }
                    None => EntryOutcome::NotAttempted {
                        path: plan.effects[i].path().to_string(),
                    },
                });
            }
            continue;
        }
        cursor += 1;

        if stopped {
            outcomes[index] = Some(EntryOutcome::NotAttempted {
                path: plan.effects[index].path().to_string(),
            });
            continue;
        }

        let effect = &plan.effects[index];
        let outcome = match effect {
            Effect::Delete { path, .. } => match authority.scratch.metadata(path)? {
                None => EntryOutcome::AlreadyAbsent { path: path.clone() },
                Some(_) => {
                    stopped = true;
                    EntryOutcome::Failed {
                        path: path.clone(),
                        error: error::refusal(
                            "reconcile/scratch-delete-unsupported",
                            "the plan asks to delete an entry present in the scratch; \
                             a scratch directory cannot have entries deleted from it",
                            JsonObject::from([("path", JsonValue::Str(path.clone()))]),
                        ),
                    }
                }
            },
            Effect::Chmod { path, mode } => apply(&MaterializeEffect::SetMode {
                path: path.clone(),
                mode: *mode,
            }),
            Effect::CreateLink { path, target } | Effect::RewriteLink { path, target, .. } => {
                let parent = path.rsplit_once('/').map(|(parent, _)| parent);
                match parent.map(|parent| authority.scratch.ensure_dir_all(parent)) {
                    Some(Err(error)) => EntryOutcome::Failed {
                        path: path.clone(),
                        error,
                    },
                    _ => apply(&MaterializeEffect::PublishLink {
                        path: path.clone(),
                        target: target.clone(),
                    }),
                }
            }
            // File writes are batched above; this arm only keeps the match
            // exhaustive.
            Effect::CreateFile { .. } | Effect::WriteFile { .. } => match file_effect(effect) {
                Some(file) => apply(&file),
                None => EntryOutcome::NotAttempted {
                    path: effect.path().to_string(),
                },
            },
        };
        if matches!(outcome, EntryOutcome::Failed { .. }) {
            stopped = true;
        }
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

/// The engine effect for one planned file write (`None` for any other kind).
fn file_effect(effect: &Effect) -> Option<MaterializeEffect> {
    match effect {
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
        } => Some(MaterializeEffect::PublishFile {
            path: path.clone(),
            hash: hash.clone(),
            claimed_size: *size,
            claimed_mode: *mode,
        }),
        _ => None,
    }
}

/// Map one engine outcome/failure onto the scratch report's own vocabulary.
/// Every field and refusal travels verbatim — the engine publishes; this
/// driver reports (Written carries `expected_*` from the plan's claims, and
/// a Failed keeps the engine's typed error untouched).
fn into_entry_outcome(
    path: String,
    applied: Result<AppliedOutcome, EngineFailure>,
) -> EntryOutcome {
    match applied {
        Ok(AppliedOutcome::PublishedFile {
            bytes,
            sha256,
            expected_size,
            expected_mode,
            mode_applied,
        }) => EntryOutcome::Written {
            path,
            bytes,
            sha256,
            expected_size,
            expected_mode,
            mode_applied,
        },
        Ok(AppliedOutcome::LinkApplied { target, outcome }) => EntryOutcome::Linked {
            path,
            target,
            outcome,
        },
        Ok(AppliedOutcome::ModeApplied { masked_mode }) => EntryOutcome::Chmodded {
            path,
            mode: masked_mode,
        },
        Ok(AppliedOutcome::ModeAbsent { reason }) => EntryOutcome::ChmodSkipped { path, reason },
        Err(failure) => EntryOutcome::Failed {
            path: failure.path,
            error: failure.error,
        },
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod create_fresh_tests {
    use super::ScratchMaterializeAuthority;
    use checkpoint_fs::backend::{self, DirEntryInfo, DirHandle, EntryMeta, HandleIdentity};
    use checkpoint_fs::RootedDir;
    use std::cell::RefCell;
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    thread_local! {
        static ATTEMPTS: RefCell<Vec<(String, u32)>> = const { RefCell::new(Vec::new()) };
    }

    struct ExclusiveProbeDir(backend::std_impl::StdDir);

    impl DirHandle for ExclusiveProbeDir {
        fn open_root(path: &Path) -> io::Result<Self> {
            backend::std_impl::StdDir::open_root(path).map(ExclusiveProbeDir)
        }
        fn open_subdir(&self, name: &OsStr) -> io::Result<Self> {
            self.0.open_subdir(name).map(ExclusiveProbeDir)
        }
        fn open_subdir_no_xdev(&self, name: &OsStr) -> io::Result<Self> {
            self.0.open_subdir_no_xdev(name).map(ExclusiveProbeDir)
        }
        fn open_file(&self, name: &OsStr) -> io::Result<File> {
            self.0.open_file(name)
        }
        fn symlink_metadata(&self, name: &OsStr) -> io::Result<EntryMeta> {
            self.0.symlink_metadata(name)
        }
        fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
            self.0.read_link(name)
        }
        fn entries(&self) -> io::Result<Vec<DirEntryInfo>> {
            self.0.entries()
        }
        fn create_dir(&self, name: &OsStr) -> io::Result<()> {
            self.0.create_dir(name)
        }
        fn create_dir_with_mode(&self, name: &OsStr, mode: u32) -> io::Result<()> {
            let first = ATTEMPTS.with(|attempts| {
                let mut attempts = attempts.borrow_mut();
                attempts.push((name.to_string_lossy().into_owned(), mode));
                attempts.len() == 1
            });
            if first {
                // Simulate another local user pre-creating the candidate name
                // before our exclusive mkdirat: creation must fail EEXIST and
                // retry with a fresh name rather than reusing the pre-existing
                // directory.
                self.0.create_dir(name)?;
            }
            self.0.create_dir_with_mode(name, mode)
        }
        fn create_staging(&self, name: &OsStr) -> io::Result<File> {
            self.0.create_staging(name)
        }
        fn rename(&self, from: &OsStr, dest_dir: &Self, to: &OsStr) -> io::Result<()> {
            self.0.rename(from, &dest_dir.0, to)
        }
        fn remove_file(&self, name: &OsStr) -> io::Result<()> {
            self.0.remove_file(name)
        }
        fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
            self.0.remove_dir(name)
        }
        fn create_symlink(&self, target: &OsStr, name: &OsStr) -> io::Result<()> {
            self.0.create_symlink(target, name)
        }
        fn chmod(&self, name: &OsStr, mode: u32) -> io::Result<()> {
            self.0.chmod(name, mode)
        }
        fn sync_dir(&self) -> io::Result<bool> {
            self.0.sync_dir()
        }
        fn identity(&self) -> io::Result<HandleIdentity> {
            self.0.identity()
        }
    }

    #[test]
    fn create_fresh_is_exclusive_mode_0700_and_retries_on_collision() {
        ATTEMPTS.with(|attempts| attempts.borrow_mut().clear());
        let base = std::env::temp_dir().join(format!(
            "ckpt-reconcile-create-fresh-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let parent = RootedDir::<ExclusiveProbeDir>::open(&base).unwrap();
        let (name, auth) =
            ScratchMaterializeAuthority::create_fresh(parent, "checkpoint-prove").unwrap();

        let attempts = ATTEMPTS.with(|attempts| attempts.borrow().clone());
        assert_eq!(attempts.len(), 2, "must retry after EEXIST collision");
        assert!(
            attempts.iter().all(|(_, mode)| *mode == 0o700),
            "every mkdir must request 0700: {attempts:?}"
        );
        assert_ne!(attempts[0].0, attempts[1].0);
        assert_eq!(name, attempts[1].0, "must not reuse the colliding name");
        assert!(name.starts_with("checkpoint-prove-"));

        let mode = std::fs::symlink_metadata(base.join(&name))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "fresh scratch directory must be mode 0700");
        assert_eq!(
            auth.scratch().identity(),
            RootedDir::<backend::std_impl::StdDir>::open(&base.join(&name))
                .unwrap()
                .identity()
        );

        drop(auth);
        let _ = std::fs::remove_dir_all(&base);
    }
}
