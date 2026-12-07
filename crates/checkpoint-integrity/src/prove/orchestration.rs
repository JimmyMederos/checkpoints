use super::compare::compare_tree;
use super::readback::{count_of, read_back, tally};
use super::target::resolve_target;
use std::path::Path;

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::{CheckpointError, ContentHash, RecordId};
use checkpoint_fs::PlatformRootedDir;
use checkpoint_history::error::{refusal, Error};
use checkpoint_history::lanes::{read_manifest, FILES_LANE};
use checkpoint_history::store::StoreReader;
use checkpoint_reconcile::plan::Effect;
use checkpoint_reconcile::{
    default_write_threads, plan_reconcile, scratch_materialize_parallel, EntryOutcome,
    MaterializeOptions, ReconcilePolicy, ScratchMaterializeAuthority, TreeManifest,
    TreeObservation,
};

use super::{
    ResolvedTarget, ENTRY_CANNOT_TELL, ENTRY_MATCHED, ENTRY_MISSING, ENTRY_WRONG_BYTES, NOT_PROVED,
    NO_FILES_LANE, PROVED, PROVE_CANNOT_TELL, PROVE_SCHEMA_VERSION, RESTORE_CANNOT_TELL,
    RESTORE_REFUSED,
};
#[allow(clippy::too_many_arguments)]
pub(super) fn prove_inner(
    store: &StoreReader,
    reference: Option<&str>,
    into: Option<&Path>,
    keep: bool,
    root: Option<&Path>,
    now: &dyn Fn() -> f64,
    sabotage: Option<&dyn Fn(&Path)>,
    cleanup: &dyn Fn(&Path) -> std::io::Result<()>,
) -> Result<JsonValue, Error> {
    let started = now();
    let resolved = store.resolve(reference)?;
    let id = resolved.id;
    let record = store
        .records
        .read(&RecordId::new(id.as_str()).map_err(Error::Checkpoint)?)?;
    let short_serial = record
        .value()
        .get("short_serial")
        .and_then(JsonValue::as_str);
    let lanes = record.value().get("lanes").and_then(JsonValue::as_object);
    let files_entry = lanes.and_then(|lanes| lanes.get(FILES_LANE));
    // ECMAScript truthiness: `!record.lanes?.files` refuses on null/false/0/"" too.
    let carries_files = match files_entry {
        Some(JsonValue::Null) | Some(JsonValue::Bool(false)) | None => false,
        Some(JsonValue::Int(0)) => false,
        Some(JsonValue::Str(text)) if text.is_empty() => false,
        Some(_) => true,
    };
    if !carries_files {
        // A checkpoint with nothing to restore cannot be "proved" by
        // restoring it, and answering `proved` for one would make the word
        // worthless on exactly the stores where it is cheapest to earn.
        let lane_names: Vec<JsonValue> = lanes
            .map(|lanes| {
                lanes
                    .iter()
                    .map(|(name, _)| JsonValue::from(name))
                    .collect()
            })
            .unwrap_or_default();
        return Err(refusal(
            NO_FILES_LANE,
            format!(
                "checkpoint {} carries no files lane, so there is no restore to rehearse",
                short_serial.unwrap_or(id.as_str())
            ),
            JsonObject::from([
                ("id", JsonValue::from(id.as_str())),
                ("lanes", JsonValue::Array(lane_names)),
                (
                    "recover",
                    JsonValue::from(
                        "`ckpt verify` reads every object in the store, including the lanes this verb cannot rehearse",
                    ),
                ),
            ]),
        ));
    }

    let payload = read_manifest(&store.blobs, &store.registry, &record, FILES_LANE)?;
    let target = resolve_target(into, &store.paths.root)?;

    // THE SCRATCH DIRECTORY GOES, AND IT GOES EVEN WHEN THIS FAILS (a
    // `finally`). A trust verb that leaves a copy of the project behind on
    // every failure is a disk filler with a nice name; `--keep` is the
    // deliberate opposite. An `--into` directory the operator named is never
    // removed — only the ones this run minted.
    let result = rehearse(
        store, &id, &record, &payload, &target, keep, root, started, now, sabotage,
    );
    // A FAILED REMOVAL IS NOT SILENT. The scratch holds a full copy of the
    // project (secrets included); swallowing the error would leave it on
    // disk with the receipt saying "deleted after this run". The proof's own
    // verdict and exit semantics are untouched — the leftover is reported
    // beside it (`cleanup_failed`) and the text receipt warns.
    let failure = if target.temporary && !keep {
        match cleanup(&target.path) {
            Ok(()) => None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => Some(JsonObject::from([
                ("path", JsonValue::from(target.display.as_str())),
                ("error", JsonValue::from(e.to_string())),
            ])),
        }
    } else {
        None
    };
    attach_cleanup_failure(result, failure, &target.display)
}

/// Attach a failed scratch-removal note to any rehearsal outcome so a leftover
/// temporary copy of the project is never silent. A non-`Checkpoint` error
/// (`Error::Io`) is wrapped in `CheckpointError::io` so it carries the same
/// `cleanup_failed` detail and message note as a typed refusal.
pub(super) fn attach_cleanup_failure(
    result: Result<JsonObject, Error>,
    failure: Option<JsonObject>,
    target_display: &str,
) -> Result<JsonValue, Error> {
    match (result, failure) {
        (Ok(object), None) => Ok(JsonValue::Object(object)),
        (Err(err), None) => Err(err),
        (Ok(mut object), Some(failure)) => {
            object.set("cleanup_failed", JsonValue::Object(failure));
            Ok(JsonValue::Object(object))
        }
        (Err(err), Some(failure)) => {
            let mut refused = match err {
                Error::Checkpoint(refused) => refused,
                Error::Io(io_err) => {
                    let message = io_err.to_string();
                    CheckpointError::io(io_err, message, JsonObject::new())
                }
            };
            // No result object to carry it: the error carries it.
            refused.message = format!(
                "{} (also: the scratch copy of the project at {} could not be removed — delete it yourself)",
                refused.message, target_display
            );
            refused
                .detail
                .set("cleanup_failed", JsonValue::Object(failure));
            Err(Error::Checkpoint(refused))
        }
    }
}

/// The rehearsal itself: plan, materialize, read back, compare the tree.
#[allow(clippy::too_many_arguments)]
fn rehearse(
    store: &StoreReader,
    id: &str,
    record: &checkpoint_format::records::CheckpointRecord,
    payload: &JsonValue,
    target: &ResolvedTarget,
    keep: bool,
    root: Option<&Path>,
    started: f64,
    now: &dyn Fn() -> f64,
    sabotage: Option<&dyn Fn(&Path)>,
) -> Result<JsonObject, Error> {
    let manifest = TreeManifest::from_payload(payload).map_err(Error::Checkpoint)?;
    // The root override is what makes a rehearsal possible at all, and it is
    // exactly as consented here as it can be: the user typed a verb
    // whose entire purpose is to restore somewhere else
    // (MUTANT:prove-refuses-its-own-rehearsal).
    let policy = ReconcilePolicy {
        accept_different_root: true,
        root_override_captured_for: manifest.root_id().map(str::to_string),
        ..ReconcilePolicy::default()
    }
    // Judged by the scratch's own filesystem, as a restore there would be:
    // a `.GIT` directory proves on a case-sensitive one (HAZARDS W23).
    .for_destination(checkpoint_fs::name_semantics_at(&target.path));
    let plan =
        plan_reconcile(&manifest, &TreeObservation::empty(), &policy).map_err(Error::Checkpoint)?;

    // Authority over the witnessed-empty scratch; every write the
    // materializer makes resolves through this handle (C2/R1). The scratch
    // itself was created by `resolve_target` (`mkdir -p` / `mkdtemp`).
    let parent_path = target
        .path
        .parent()
        .ok_or_else(|| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "prove target has no parent directory",
            ))
        })?
        .to_path_buf();
    let name = target
        .path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "prove target has no final component",
            ))
        })?;
    let parent = PlatformRootedDir::open(&parent_path).map_err(Error::Checkpoint)?;
    let authority =
        ScratchMaterializeAuthority::from_directory(parent, &name).map_err(Error::Checkpoint)?;
    // The write pass fans file publishes across a bounded pool of OS threads;
    // the report (and every refusal) is identical to the sequential path.
    let report = scratch_materialize_parallel(
        &plan,
        &authority,
        &store.blobs,
        MaterializeOptions::default(),
        default_write_threads(),
    )
    .map_err(Error::Checkpoint)?;

    // A CORRUPT OBJECT STOPS THE REHEARSAL. The first Failed outcome with a
    // `cas/*` code is the same refusal raised when the executor's read
    // path fails (MUTANT:prove-swallows-the-corrupt-object-refusal); the
    // cause is carried whole. A failure of the scratch itself (ENOSPC, a
    // write refusal) propagates as itself only when every object it did not
    // get past reads intact: damage, then cannot-tell, outrank it.
    //
    // A `cas/*` failure is classified the way verify classifies it (H126):
    // an object we could not READ (EACCES, EIO, our own size budget) says
    // nothing about its bytes, so it is cannot-tell, not "did not come
    // back". Damage anywhere outranks cannot-tell, as in the verdict.
    //
    // "Anywhere" means every object of the checkpoint, not only the ones
    // the materializer reached: it stops at its first failure and its file
    // pool is parallel, so which entries were attempted depends on timing.
    // Every object it did not get past is read here (the same verifying
    // read, once per address, in plan order; see `judge_failures`), so the
    // verdict and the cause it names depend only on the store.
    let judged = judge_failures(&plan.effects, &report.outcomes, &|hash| {
        store.blobs.read_bytes(hash).map(|_| ())
    });
    match judged {
        None => {}
        Some(RehearsalFailure::Damaged(error)) => {
            return Err(restore_refused(id, record, &target.display, &error));
        }
        Some(RehearsalFailure::CannotTell(error)) => {
            return Err(restore_cannot_tell(id, record, &target.display, &error));
        }
        Some(RehearsalFailure::Other(error)) => return Err(Error::Checkpoint(error)),
    }

    // What the materializer ACTUALLY did, per path. The verdict still comes
    // from the disk — this map exists so an effect the rehearsal could not
    // exercise (an `Unsupported` outcome; no effect in the current
    // vocabulary produces one) is NAMED in the verdict rather than read back
    // as if it had run. Chmod effects arise only for seeded trees
    // (`TreeObservation::empty()` plans are all-create), so a fresh-scratch
    // rehearsal sees Written/Linked/AlreadyAbsent; fresh-write mode claims
    // land via `Written.mode_applied` and are re-observed off the disk.
    let accounts: std::collections::HashMap<&str, &EntryOutcome> = report
        .outcomes
        .iter()
        .map(|outcome| (outcome.path(), outcome))
        .collect();

    if let Some(sabotage) = sabotage {
        sabotage(&target.path);
    }

    let readback = read_back(&manifest, target, &accounts)?;
    let counts = tally(&readback.rows);
    // The verdict is the worst per-entry outcome, and cannot-tell is its own
    // answer rather than a rounded-down pass. (MUTANT:prove-never-proves)
    let state = if count_of(&counts, ENTRY_WRONG_BYTES) > 0 || count_of(&counts, ENTRY_MISSING) > 0
    {
        NOT_PROVED
    } else if count_of(&counts, ENTRY_CANNOT_TELL) > 0 {
        PROVE_CANNOT_TELL
    } else {
        PROVED
    };

    let short_serial = record
        .value()
        .get("short_serial")
        .and_then(JsonValue::as_str);
    let ts = record.value().get("ts").and_then(JsonValue::as_str);
    let written = report
        .outcomes
        .iter()
        .filter(|outcome| {
            matches!(
                outcome,
                EntryOutcome::Written { .. } | EntryOutcome::Linked { .. }
            )
        })
        .count() as i64;
    let findings: Vec<JsonValue> = readback
        .rows
        .iter()
        .filter(|row| {
            row.as_object()
                .and_then(|row| row.get("state"))
                .and_then(JsonValue::as_str)
                != Some(ENTRY_MATCHED)
        })
        .cloned()
        .collect();
    let tree = match root {
        None => JsonValue::Null,
        Some(root) => compare_tree(&manifest, root)?,
    };
    let elapsed = now() - started;

    // Key order mirrors the ECMAScript object literal;
    // canonicalization makes order non-contractual, but the --json render
    // prints insertion order.
    Ok(JsonObject::from([
        ("schema_version", JsonValue::Int(PROVE_SCHEMA_VERSION)),
        ("state", JsonValue::from(state)),
        (
            "checkpoint",
            JsonValue::Object(JsonObject::from([
                ("id", JsonValue::from(id)),
                (
                    "short_serial",
                    short_serial.map(JsonValue::from).unwrap_or(JsonValue::Null),
                ),
                ("ts", ts.map(JsonValue::from).unwrap_or(JsonValue::Null)),
            ])),
        ),
        ("target", JsonValue::from(target.display.as_str())),
        ("kept", JsonValue::Bool(keep)),
        ("temporary", JsonValue::Bool(target.temporary)),
        (
            "entries",
            JsonValue::Object(JsonObject::from([
                ("total", JsonValue::Int(manifest.entries().len() as i64)),
                ("files", JsonValue::Int(readback.files as i64)),
                ("links", JsonValue::Int(readback.links as i64)),
                ("bytes", JsonValue::Int(readback.bytes as i64)),
            ])),
        ),
        ("counts", counts),
        // The restore's OWN account of what it did, carried beside the
        // verdict and never used to reach it. Over a fresh scratch every
        // counter but `written` is zero; `written` counts files AND links,
        // (each link creation counts)
        (
            "restore_summary",
            JsonValue::Object(JsonObject::from([
                ("deleted", JsonValue::Int(0)),
                ("skipped", JsonValue::Int(0)),
                ("written", JsonValue::Int(written)),
                ("verified", JsonValue::Int(0)),
                ("announced", JsonValue::Int(0)),
                ("announced_overwrites", JsonValue::Int(0)),
                ("announced_overwrite_bytes", JsonValue::Int(0)),
                ("removed_dirs", JsonValue::Int(0)),
                ("announced_dirs", JsonValue::Int(0)),
                ("mode_repaired", JsonValue::Int(0)),
                ("mode_unclaimed", JsonValue::Int(0)),
                ("mode_unenforceable", JsonValue::Int(0)),
            ])),
        ),
        ("findings", JsonValue::Array(findings)),
        ("tree", tree),
        ("elapsed_ms", JsonValue::Int(elapsed as i64)),
    ]))
}

/// `prove/restore-refused` with the cause carried whole
/// including where the object went (nowhere —
/// this nucleus never quarantines; the detail says so).
fn restore_refused(
    id: &str,
    record: &checkpoint_format::records::CheckpointRecord,
    target: &str,
    cause: &CheckpointError,
) -> Error {
    let short_serial = record
        .value()
        .get("short_serial")
        .and_then(JsonValue::as_str);
    refusal(
        RESTORE_REFUSED,
        format!(
            "checkpoint {} did NOT come back: the restore was refused reading one of its objects ({})",
            short_serial.unwrap_or(id),
            cause.code
        ),
        JsonObject::from([
            ("id", JsonValue::from(id)),
            ("target", JsonValue::from(target)),
            (
                "cause",
                JsonValue::Object(JsonObject::from([
                    ("code", JsonValue::from(cause.code)),
                    ("message", JsonValue::from(cause.message.as_str())),
                    ("detail", JsonValue::Object(cause.detail.clone())),
                ])),
            ),
            (
                "recover",
                JsonValue::from(
                    "`ckpt verify` reads every object in the store and reports which ones are damaged, gone, or fine — this verb stopped at the first one a restore could not read",
                ),
            ),
        ]),
    )
}

/// `prove/restore-cannot-tell`: the restore could not READ one of the
/// checkpoint's objects (an errno verify calls cannot-tell, or our own size
/// budget). Nothing is being claimed about the bytes; the cause is carried
/// whole.
fn restore_cannot_tell(
    id: &str,
    record: &checkpoint_format::records::CheckpointRecord,
    target: &str,
    cause: &CheckpointError,
) -> Error {
    let short_serial = record
        .value()
        .get("short_serial")
        .and_then(JsonValue::as_str);
    refusal(
        RESTORE_CANNOT_TELL,
        format!(
            "cannot tell whether checkpoint {} comes back: the restore could not read one of its objects ({}), so nothing is being claimed about its bytes",
            short_serial.unwrap_or(id),
            cause.code
        ),
        JsonObject::from([
            ("id", JsonValue::from(id)),
            ("target", JsonValue::from(target)),
            (
                "cause",
                JsonValue::Object(JsonObject::from([
                    ("code", JsonValue::from(cause.code)),
                    ("message", JsonValue::from(cause.message.as_str())),
                    ("detail", JsonValue::Object(cause.detail.clone())),
                ])),
            ),
            (
                "recover",
                JsonValue::from(
                    "`ckpt verify` names every object it could not read; make it readable (permissions, the disk) and run this again",
                ),
            ),
        ]),
    )
}

/// The object a planned file write reads, when its claim names one. A
/// missing or malformed claim is the materializer's own typed refusal when
/// attempted; it is not an object fact to check here.
fn planned_object(effect: &Effect) -> Option<ContentHash> {
    match effect {
        Effect::CreateFile { hash, .. } | Effect::WriteFile { hash, .. } => {
            hash.as_deref().and_then(|hash| ContentHash::new(hash).ok())
        }
        _ => None,
    }
}

/// What a failed rehearsal says, once every object it did not get past has
/// been looked at.
#[derive(Debug)]
pub(super) enum RehearsalFailure {
    /// An object is missing or corrupt: not proved.
    Damaged(CheckpointError),
    /// Objects could not be read, and none is damaged: cannot tell.
    CannotTell(CheckpointError),
    /// The rehearsal itself failed (the scratch, not the store), and every
    /// object it did not get past reads intact: that refusal, as itself.
    Other(CheckpointError),
}

/// Judge a rehearsal that stopped. `outcomes` are in plan order, one per
/// effect. Every object the materializer did not finish with (failed, or
/// never attempted) is read with `read`, once per distinct address, in plan
/// order, so the verdict and its cause depend only on the store, never on
/// which entry failed first. Damage outranks cannot-tell, and both outrank
/// a failure of the scratch. `None` when nothing failed.
pub(super) fn judge_failures(
    effects: &[Effect],
    outcomes: &[EntryOutcome],
    read: &dyn Fn(&ContentHash) -> Result<(), CheckpointError>,
) -> Option<RehearsalFailure> {
    let first = outcomes.iter().find_map(|outcome| match outcome {
        EntryOutcome::Failed { error, .. } => Some(error),
        _ => None,
    })?;
    let mut seen = std::collections::HashSet::new();
    let mut causes: Vec<CheckpointError> = Vec::new();
    for (effect, outcome) in effects.iter().zip(outcomes) {
        let hash = planned_object(effect);
        match outcome {
            EntryOutcome::Failed { error, .. } if error.code.starts_with("cas/") => {
                if let Some(hash) = &hash {
                    seen.insert(hash.as_str().to_string());
                }
                causes.push(error.clone());
            }
            EntryOutcome::Failed { .. } | EntryOutcome::NotAttempted { .. } => {
                let Some(hash) = hash else { continue };
                if !seen.insert(hash.as_str().to_string()) {
                    continue;
                }
                if let Err(error) = read(&hash) {
                    causes.push(error);
                }
            }
            _ => {}
        }
    }
    if let Some(damage) = causes.iter().find(|error| {
        crate::verify::classify_checkpoint_error(error) != crate::verify::VERIFY_CANNOT_TELL
    }) {
        return Some(RehearsalFailure::Damaged(damage.clone()));
    }
    // Cannot-tell about the store outranks a failure of the scratch.
    match causes.into_iter().next() {
        Some(cause) => Some(RehearsalFailure::CannotTell(cause)),
        None => Some(RehearsalFailure::Other(first.clone())),
    }
}
