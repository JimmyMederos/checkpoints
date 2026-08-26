//! `proveCheckpoint` — DOES THIS CHECKPOINT ACTUALLY COME BACK? Ported from
//! the frozen `prove-verb.mjs` (tree 9005218a). The rehearsal restores one
//! checkpoint into a scratch directory through the REAL Gate-1 machinery —
//! `TreeManifest` → `plan_reconcile` → `scratch_materialize`, the same
//! planner/materializer a live restore will run (the JS calls
//! `planRestoreFiles` + `executeRestoreFiles` for the same reason: anything
//! less rehearses the wrong play) — then re-reads every manifest entry off
//! the disk and re-hashes it HERE, because the materializer's own report is
//! the claim under test, never the evidence.
//!
//! Three verdicts, never two: `proved` | `not-proved` | `cannot-tell`, and
//! the CLI exit code carries them (0 / 1 / 3).
//!
//! ## What this port reuses and what it classifies
//!
//! - The scratch write pass is `checkpoint_reconcile::scratch_materialize`
//!   over a witnessed-empty directory (`ScratchMaterializeAuthority`), so a
//!   rehearsal can never touch a byte outside the scratch — the structural
//!   property the JS gets from `resolveForWrite`.
//! - A corrupt or missing object surfaces as the FIRST `Failed` outcome with
//!   a `cas/*` code and becomes `prove/restore-refused` with the cause
//!   carried whole, exactly as the JS wraps the executor's `cas/*` throws.
//! - **Links and modes EXECUTE in the rehearsal** (Gate-1 audit correction
//!   4, materializer half — commit 4ceac09f; the R-1/R-3 `Unsupported`
//!   interlude is over). Link entries are created with their targets
//!   verbatim (A5) and fresh-write mode claims are chmod'd on
//!   (`Written.mode_applied`), so prove now exercises the same effects real
//!   FILES recovery will perform. Read-back verifies both off the DISK,
//!   never off the materializer's report: a link is re-read with
//!   `readlink` and compared verbatim against the manifest's claim
//!   (`proveLink`, `prove-verb.mjs:316-338`), a mode is re-observed with
//!   the same lstat as before. An `Unsupported` outcome — no effect in the
//!   current vocabulary produces one — is read back as `cannot-tell` with
//!   the reason named, NEVER as `missing` (that would call a healthy
//!   checkpoint damaged) and never as `matched` (that would fake a
//!   verdict): a rehearsal that could not exercise an effect the real
//!   recovery performs says so in the verdict. The conformance corpus
//!   captures zero links, so no expected answer exercises the link rows.
//! - **`restore_summary.written` counts files and links**, exactly as the
//!   JS executor counts link creations in `written`
//!   (`files-restore.mjs:1111`) — since correction 4 the rehearsal creates
//!   links, so the JS counting is ported outright. Corpus-safe (zero
//!   links): no expected answer changes.
//! - **The quarantine divergence (lane E's, carried):** the JS CAS read moves
//!   a corrupt object into `quarantine/`; this read-only nucleus leaves it in
//!   place, so a `cas/corrupt-object` cause carries `quarantined: null` and
//!   the message spelling `; not quarantined (read-only nucleus)` where the
//!   JS has the quarantine path. The corpus comparator tolerates exactly
//!   those two leaves.
//! - **Mode and link-target observation leave the handle layer for one bare
//!   call each** on the scratch path: `std::fs::symlink_metadata` for the
//!   mode bits (`EntryMeta` carries kind+len but no mode bits in Gate 1, and
//!   the JS reads the mode off the same `lstat` it existence-checks with)
//!   and `std::fs::read_link` for the link target (checkpoint-fs exposes no
//!   read-link primitive in Gate 1, and the JS `readlink` follows nothing).
//!   The path is authority-owned scratch and the entry path is C5-validated;
//!   neither call follows the terminal component, so A5 holds. Content reads
//!   stay fully handle-contained through `RootedDir`.
//! - **Read-back error spellings:** `RootedDir` refuses `fs/type-mismatch`
//!   where the JS hits a raw errno — a directory at a file's path maps onto
//!   the JS `EISDIR`, a non-directory walk component onto `ENOTDIR` (the same
//!   mapping verify makes for a directory at an object path). A symlink
//!   planted at a manifest path is `cannot-tell` here where the JS `open`
//!   would FOLLOW it and hash the target (possibly outside the scratch):
//!   hardening per FS-THREAT-MODEL C3, reachable only on a hostile tree.
//! - **The `.checkpoint-prove` control directory does not exist here.** The
//!   JS executor writes restore-intent bookkeeping into it and removes it on
//!   success; the Gate-1 materializer writes effects only, so there is
//!   nothing to sweep.
//! - `captured_for` on the plan's root override mirrors the JS
//!   `payload.root_id ?? null` (`files-lane.mjs:906`), not the literal
//!   `"prove"` the reconcile crate's doc comment suggests; the value never
//!   reaches the prove result either way.

use std::path::{Component, Path, PathBuf};

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::{CheckpointError, RecordId};
use checkpoint_fs::{ByteBudget, PlatformRootedDir};
use checkpoint_history::error::{refusal, Error};
use checkpoint_history::lanes::{read_manifest, FILES_LANE};
use checkpoint_history::store::StoreReader;
use checkpoint_reconcile::{
    plan_reconcile, scratch_materialize, EntryOutcome, ManifestEntry, ReconcilePolicy,
    ScratchMaterializeAuthority, TreeManifest, TreeObservation, MODE_MASK,
};

use crate::verify::format_bytes;

pub const PROVE_SCHEMA_VERSION: i64 = 1;

/// Every entry came back byte-for-byte.
pub const PROVED: &str = "proved";
/// At least one did not.
pub const NOT_PROVED: &str = "not-proved";
/// Something could not be checked, so nothing is being claimed.
pub const PROVE_CANNOT_TELL: &str = "cannot-tell";

/// Per-entry outcomes (`prove-verb.mjs:78-81`). `matched` is the only one
/// that is good news.
pub const ENTRY_MATCHED: &str = "matched";
pub const ENTRY_WRONG_BYTES: &str = "wrong-bytes";
pub const ENTRY_MISSING: &str = "missing";
pub const ENTRY_CANNOT_TELL: &str = "cannot-tell";

/// How many mismatched entries the TEXT render names before it counts the
/// rest.
pub const ENTRY_SAMPLE: usize = 10;

/// The four refusal codes this verb raises on its own authority (the rest
/// arrive from the store walk underneath).
const NO_FILES_LANE: &str = "prove/no-files-lane";
const RESTORE_REFUSED: &str = "prove/restore-refused";
const TARGET_INSIDE_STORE: &str = "prove/target-inside-store";
const TARGET_NOT_EMPTY: &str = "prove/target-not-empty";

/// Where to rehearse: the absolute target and whether this run made it up
/// (temporary) or the operator named it (`--into`).
struct ResolvedTarget {
    path: PathBuf,
    display: String,
    temporary: bool,
}

/// Rehearse a restore and check the bytes that land.
///
/// `reference` is the checkpoint (`None` means the head you are on).
/// `into` is a target directory that MUST be empty or absent; absent it, a
/// fresh temporary one is made under the OS temp dir and removed again
/// unless `keep`. `root` is the live tree to compare against at the end
/// (READ only); `None` skips the comparison (`--no-tree`).
///
/// The store is only ever READ — by BOTH target branches: an `--into`
/// directory and the minted temporary scratch alike pass the canonicalized
/// inside-store refusal, so a symlinked alias of the store or a TMPDIR
/// pointed into it is refused, never written (N-1). The scratch is written
/// through the
/// witnessed-empty authority and — when temporary and not kept — removed
/// even when this returns an error (the JS `finally`).
pub fn prove_checkpoint(
    store: &StoreReader,
    reference: Option<&str>,
    into: Option<&Path>,
    keep: bool,
    root: Option<&Path>,
    now: impl Fn() -> f64,
) -> Result<JsonValue, Error> {
    prove_inner(store, reference, into, keep, root, &now, None)
}

/// `prove_checkpoint` with a test-only sabotage hook fired against the
/// scratch directory after materialization and before read-back — the only
/// way to exercise the missing/cannot-tell read-back rows without faking a
/// verdict. Not part of the operator surface.
#[doc(hidden)]
pub fn prove_checkpoint_for_testing(
    store: &StoreReader,
    reference: Option<&str>,
    into: Option<&Path>,
    keep: bool,
    root: Option<&Path>,
    now: impl Fn() -> f64,
    sabotage: Option<&dyn Fn(&Path)>,
) -> Result<JsonValue, Error> {
    prove_inner(store, reference, into, keep, root, &now, sabotage)
}

#[allow(clippy::too_many_arguments)]
fn prove_inner(
    store: &StoreReader,
    reference: Option<&str>,
    into: Option<&Path>,
    keep: bool,
    root: Option<&Path>,
    now: &dyn Fn() -> f64,
    sabotage: Option<&dyn Fn(&Path)>,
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
    // JS truthiness: `!record.lanes?.files` refuses on null/false/0/"" too.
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
                        "`checkpoint verify` reads every object in the store, including the lanes this verb cannot rehearse",
                    ),
                ),
            ]),
        ));
    }

    let payload = read_manifest(&store.blobs, &store.registry, &record, FILES_LANE)?;
    let target = resolve_target(into, &store.paths.root)?;

    // THE SCRATCH DIRECTORY GOES, AND IT GOES EVEN WHEN THIS THROWS (the JS
    // `finally`). A trust verb that leaves a copy of the project behind on
    // every failure is a disk filler with a nice name; `--keep` is the
    // deliberate opposite. An `--into` directory the operator named is never
    // removed — only the ones this run minted.
    let result = rehearse(
        store, &id, &record, &payload, &target, keep, root, started, now, sabotage,
    );
    if target.temporary && !keep {
        let _ = std::fs::remove_dir_all(&target.path);
    }
    result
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
) -> Result<JsonValue, Error> {
    let manifest = TreeManifest::from_payload(payload).map_err(Error::Checkpoint)?;
    // The root override is what makes a rehearsal possible at all, and it is
    // exactly as consented here as the audit asked: the user typed a verb
    // whose entire purpose is to restore somewhere else
    // (MUTANT:prove-refuses-its-own-rehearsal).
    let policy = ReconcilePolicy {
        accept_different_root: true,
        root_override_captured_for: manifest.root_id().map(str::to_string),
        ..ReconcilePolicy::default()
    };
    let plan =
        plan_reconcile(&manifest, &TreeObservation::empty(), &policy).map_err(Error::Checkpoint)?;

    // Authority over the witnessed-empty scratch; every write the
    // materializer makes resolves through this handle (C2/R1). The scratch
    // itself was created by `resolve_target` (the JS `mkdir -p` / `mkdtemp`).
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
    let report = scratch_materialize(&plan, &authority, &store.blobs).map_err(Error::Checkpoint)?;

    // A CORRUPT OBJECT STOPS THE REHEARSAL. The first Failed outcome with a
    // `cas/*` code is the same refusal the JS raises when the executor's read
    // path throws one (MUTANT:prove-swallows-the-corrupt-object-refusal); the
    // cause is carried whole. Anything else propagates as itself, exactly as
    // the JS rethrows a non-cas failure.
    for outcome in &report.outcomes {
        if let EntryOutcome::Failed { error, .. } = outcome {
            if error.code.starts_with("cas/") {
                return Err(restore_refused(id, record, &target.display, error));
            }
            return Err(Error::Checkpoint(error.clone()));
        }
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

    // Key order mirrors the JS object literal (`prove-verb.mjs:178-199`);
    // canonicalization makes order non-contractual, but the --json render
    // prints insertion order.
    Ok(JsonValue::Object(JsonObject::from([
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
        // exactly as the JS executor counts link creations
        // (`files-restore.mjs:1111`).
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
    ])))
}

/// `prove/restore-refused` with the cause carried whole
/// (`prove-verb.mjs:149-156`), including where the object went (nowhere —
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
                    "`checkpoint verify` reads every object in the store and reports which ones are damaged, gone, or fine — this verb stopped at the first one a restore could not read",
                ),
            ),
        ]),
    )
}

/// Where to rehearse (`prove-verb.mjs:207-233`). A non-empty target is
/// REFUSED — the executor deletes what the manifest lacks, so pointing this
/// verb at a directory with anything in it would hand a rehearsal the
/// authority of the real thing. The inside-store refusal is decided on
/// CANONICALIZED paths, not the lexical spelling: a symlinked alias of the
/// store is still the store. The reported `target` keeps the operator's
/// spelling; only the refusal consults the canonical form.
fn resolve_target(into: Option<&Path>, store_root: &Path) -> Result<ResolvedTarget, Error> {
    let Some(into) = into else {
        // mkdtemp("checkpoint-prove-"): a fresh temporary directory nobody
        // else can be using. The name is minted here (not by the authority)
        // so the result can name it before authority acquisition.
        let parent = std::env::temp_dir();
        let name = fresh_name("checkpoint-prove");
        let path = parent.join(&name);
        // N-1: the minted scratch runs the SAME canonicalized inside-store
        // refusal as an operator-named --into. TMPDIR pointed inside the
        // store would otherwise write checkpoint-prove-* INTO the store root
        // — and --keep would leave it there — so "the store is only ever
        // READ" holds for both branches or neither.
        assert_not_inside_store(&path, store_root)?;
        std::fs::create_dir_all(&path)?;
        return Ok(ResolvedTarget {
            display: path.display().to_string(),
            path,
            temporary: true,
        });
    };

    let path = lexical_resolve(into)?;
    let display = path.display().to_string();
    assert_not_inside_store(&path, store_root)?;
    match std::fs::read_dir(&path) {
        Ok(entries) => {
            let mut holds: Vec<String> = Vec::new();
            for entry in entries {
                let entry = entry?;
                holds.push(entry.file_name().to_string_lossy().into_owned());
            }
            if !holds.is_empty() {
                // MUTANT:prove-rehearses-into-an-occupied-directory
                let count = holds.len();
                holds.truncate(5);
                return Err(refusal(
                    TARGET_NOT_EMPTY,
                    format!(
                        "refusing to rehearse into {display}: it holds {count} {} already",
                        if count == 1 { "entry" } else { "entries" }
                    ),
                    JsonObject::from([
                        ("target", JsonValue::from(display.as_str())),
                        (
                            "holds",
                            JsonValue::Array(holds.into_iter().map(JsonValue::from).collect()),
                        ),
                        (
                            "recover",
                            JsonValue::from(
                                "a restore DELETES what the checkpoint does not hold, so this verb only ever writes into an empty directory — omit --into and it uses a temporary one",
                            ),
                        ),
                    ]),
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // An ABSENT directory is a target this verb creates (the JS
            // `mkdir(recursive)`); anything else propagates, because a target
            // we cannot read is not a target we may assume is empty. That
            // assumption is the one that deletes a tree.
            std::fs::create_dir_all(&path)?;
        }
        Err(err) => return Err(err.into()),
    }
    Ok(ResolvedTarget {
        display,
        path,
        temporary: false,
    })
}

/// The inside-store refusal, shared by both target branches and decided on
/// CANONICALIZED paths, not the lexical spelling: a symlinked alias of the
/// store is still the store, and a TMPDIR inside the store is still inside
/// it. The reported `target` keeps the operator's (or the minted) spelling;
/// only the refusal consults the canonical form. A lexical escape is not
/// the only way in, so the lexical prefix check runs first and the
/// canonical one follows: the store root exists, the target may not —
/// canonicalize its deepest existing ancestor and re-append the tail (the
/// same check checkpoint-salvage runs on `--dest`).
fn assert_not_inside_store(path: &Path, store_root: &Path) -> Result<(), Error> {
    let store = lexical_resolve(store_root)?;
    let display = path.display().to_string();
    let store_display = store.display().to_string();
    let inside_store = || {
        refusal(
            TARGET_INSIDE_STORE,
            format!("refusing to rehearse into {display}: that is inside the store itself"),
            JsonObject::from([
                ("target", JsonValue::from(display.as_str())),
                ("store", JsonValue::from(store_display.as_str())),
            ]),
        )
    };
    if display == store_display
        || display.starts_with(&format!("{store_display}{}", std::path::MAIN_SEPARATOR))
    {
        return Err(inside_store());
    }
    let store_canonical = std::fs::canonicalize(&store)?;
    let target_canonical = canonicalize_lenient(path)?;
    if target_canonical == store_canonical || target_canonical.starts_with(&store_canonical) {
        return Err(inside_store());
    }
    Ok(())
}

/// `path.resolve(p)`: lexical only (no symlink resolution), relative to the
/// process cwd. Same normalization the CLI's `resolve_store_root` applies.
fn lexical_resolve(path: &Path) -> Result<PathBuf, Error> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

/// `fs.realpath` for a path that may not exist yet: canonicalize the deepest
/// EXISTING ancestor, then re-append the non-existing tail. A middle
/// component that is a dangling symlink cannot be canonicalized (and cannot
/// be written through either); the tail past it is re-appended lexically.
fn canonicalize_lenient(path: &Path) -> Result<PathBuf, Error> {
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = path.to_path_buf();
    loop {
        match std::fs::canonicalize(&cursor) {
            Ok(resolved) => {
                let mut out = resolved;
                for part in tail.iter().rev() {
                    out.push(part);
                }
                return Ok(out);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => match cursor.file_name() {
                Some(name) => {
                    tail.push(name.to_os_string());
                    cursor.pop();
                }
                // The filesystem root itself does not resolve: nothing
                // further to strip, so the error is the answer.
                None => return Err(err.into()),
            },
            Err(err) => return Err(err.into()),
        }
    }
}

/// A unique scratch name under the OS temp dir: `{prefix}-{pid:x}-{16 hex}`,
/// the same construction `ScratchMaterializeAuthority::create_fresh` uses.
fn fresh_name(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let tick = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut x = nanos ^ tick.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    format!("{prefix}-{:x}-{x:016x}", std::process::id())
}

/// The read-back tally: rows plus the JS `files`/`links`/`bytes` counters
/// with their exact increment points (`prove-verb.mjs:241-300`).
struct ReadBack {
    rows: Vec<JsonValue>,
    files: u64,
    links: u64,
    bytes: u64,
}

/// READ THE DISK. Not the materializer's report — that is the claim being
/// tested. Every manifest entry is re-read from the scratch and re-hashed
/// here, so the verdict comes from the bytes that landed. `accounts` is the
/// materializer's per-path account, consulted ONLY to name an effect the
/// rehearsal could not exercise (an `Unsupported` outcome) instead of
/// guessing at the disk.
fn read_back(
    manifest: &TreeManifest,
    target: &ResolvedTarget,
    accounts: &std::collections::HashMap<&str, &EntryOutcome>,
) -> Result<ReadBack, Error> {
    // A second handle over the same directory: the write authority is
    // consumed by the materializer, and read-back gets its own contained
    // root rather than reaching into private state.
    let root = PlatformRootedDir::open(&target.path).map_err(Error::Checkpoint)?;
    let mut rows = Vec::new();
    let mut files = 0u64;
    let mut links = 0u64;
    let mut bytes = 0u64;
    let mode_observable = !cfg!(windows);

    for entry in manifest.entries() {
        let ManifestEntry::File {
            path,
            hash,
            size,
            mode,
        } = entry
        else {
            // A link entry. `links` counts BEFORE the check, exactly as the
            // JS increments before `proveLink`.
            links += 1;
            let (path, claimed) = match entry {
                ManifestEntry::Link { path, target } => (path.as_str(), target.as_str()),
                ManifestEntry::File { .. } => unreachable!("the else of a File match"),
            };
            rows.push(prove_link(
                path,
                claimed,
                accounts.get(path).copied(),
                &target.path,
            ));
            continue;
        };

        // The JS lstat: absence is the entry NOT COMING BACK (the failure
        // this verb exists to catch); anything else is a question it could
        // not answer. Neither becomes a pass.
        match root.metadata(path) {
            Ok(None) => {
                rows.push(row(&[
                    ("path", JsonValue::from(path.as_str())),
                    ("state", JsonValue::from(ENTRY_MISSING)),
                    (
                        "detail",
                        JsonValue::from("the restore did not produce this file"),
                    ),
                ]));
                continue;
            }
            Ok(Some(_)) => {}
            Err(error) => {
                rows.push(row(&[
                    ("path", JsonValue::from(path.as_str())),
                    ("state", JsonValue::from(ENTRY_CANNOT_TELL)),
                    (
                        "detail",
                        JsonValue::from(format!("{} reading it back", readback_code(&error))),
                    ),
                ]));
                continue;
            }
        }

        // The mode half of the JS lstat (see the module docs for why this
        // one read leaves the handle layer). Done BEFORE the hash so a
        // vanished file lands exactly where the JS lstat failure lands.
        #[cfg(unix)]
        let mut observed_mode: Option<u32> = None;
        // Off-Unix the mode read answers nothing, so there is nothing to
        // assign: a constant None keeps the later verdict code uniform.
        #[cfg(not(unix))]
        let observed_mode: Option<u32> = None;
        if mode.is_some() && mode_observable {
            match std::fs::symlink_metadata(target.path.join(path)) {
                #[cfg(unix)]
                Ok(metadata) => {
                    use std::os::unix::fs::PermissionsExt;
                    observed_mode = Some(metadata.permissions().mode() & MODE_MASK);
                }
                // Mode observability is a POSIX affordance: off-Unix this
                // read answers nothing and the file counts as unenforceable
                // (same verdict checkpoint-fs carries for its mode legs).
                #[cfg(not(unix))]
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    rows.push(row(&[
                        ("path", JsonValue::from(path.as_str())),
                        ("state", JsonValue::from(ENTRY_MISSING)),
                        (
                            "detail",
                            JsonValue::from("the restore did not produce this file"),
                        ),
                    ]));
                    continue;
                }
                Err(error) => {
                    rows.push(row(&[
                        ("path", JsonValue::from(path.as_str())),
                        ("state", JsonValue::from(ENTRY_CANNOT_TELL)),
                        (
                            "detail",
                            JsonValue::from(format!(
                                "{} reading it back",
                                checkpoint_format::os_code(&error)
                            )),
                        ),
                    ]));
                    continue;
                }
            }
        }
        files += 1;

        // A file that landed and cannot be read is cannot-tell, never a
        // match. The only way to earn `matched` in this loop is for the
        // bytes to be read and to hash to the manifest's own address.
        let (hashed_bytes, hashed) = match root.hash_file_streaming(path, ByteBudget::FILES_CONTENT)
        {
            Ok(None) => {
                // Vanished between lstat and open: the JS `open()` ENOENT,
                // which is cannot-tell at THIS step (missing only comes from
                // the lstat step).
                rows.push(row(&[
                    ("path", JsonValue::from(path.as_str())),
                    ("state", JsonValue::from(ENTRY_CANNOT_TELL)),
                    (
                        "detail",
                        JsonValue::from("ENOENT reading the restored file"),
                    ),
                ]));
                continue;
            }
            Ok(Some((outcome, hex))) => (outcome.bytes, hex),
            Err(error) => {
                rows.push(row(&[
                    ("path", JsonValue::from(path.as_str())),
                    ("state", JsonValue::from(ENTRY_CANNOT_TELL)),
                    (
                        "detail",
                        JsonValue::from(format!(
                            "{} reading the restored file",
                            readback_code(&error)
                        )),
                    ),
                ]));
                continue;
            }
        };
        bytes += hashed_bytes;

        if hash.as_deref() != Some(hashed.as_str()) {
            // `expected: entry.hash` — absent from the JSON when the manifest
            // carries no hash claim (JS `undefined` is dropped by stringify).
            let mut finding = vec![
                ("path", JsonValue::from(path.as_str())),
                ("state", JsonValue::from(ENTRY_WRONG_BYTES)),
            ];
            if let Some(expected) = hash {
                finding.push(("expected", JsonValue::from(expected.as_str())));
            }
            finding.push(("actual", JsonValue::from(hashed.as_str())));
            finding.push((
                "detail",
                JsonValue::from(format!(
                    "restored {hashed_bytes} byte(s) hashing to {}, manifest says {}",
                    slice12(Some(hashed.as_str())),
                    slice12(hash.as_deref())
                )),
            ));
            rows.push(row(&finding));
            continue;
        }
        if *size != Some(hashed_bytes) {
            // Unreachable while sha256 holds, and kept because "the hash
            // matched so the size must have" is a proof about the hash
            // function rather than about this store. It costs one
            // comparison.
            rows.push(row(&[
                ("path", JsonValue::from(path.as_str())),
                ("state", JsonValue::from(ENTRY_WRONG_BYTES)),
                (
                    "detail",
                    JsonValue::from(format!(
                        "restored {hashed_bytes} byte(s), manifest says {}",
                        size.map(|size| size.to_string())
                            .unwrap_or_else(|| "undefined".to_string())
                    )),
                ),
            ]));
            continue;
        }
        let mut matched = vec![
            ("path", JsonValue::from(path.as_str())),
            ("state", JsonValue::from(ENTRY_MATCHED)),
        ];
        matched.extend(mode_verdict(*mode, observed_mode, mode_observable));
        rows.push(row(&matched));
    }
    Ok(ReadBack {
        rows,
        files,
        links,
        bytes,
    })
}

/// `proveLink` (`prove-verb.mjs:316-338`): read the restored link back
/// WITHOUT following it and compare the target verbatim, as the manifest
/// stored it — a link that points somewhere else is a restored tree that
/// behaves differently from the captured one. The verdict comes from the
/// disk; the materializer's account is consulted first ONLY so an effect
/// the rehearsal could not exercise is named rather than guessed at.
fn prove_link(
    path: &str,
    claimed: &str,
    outcome: Option<&EntryOutcome>,
    scratch: &Path,
) -> JsonValue {
    match outcome {
        Some(EntryOutcome::Linked { .. }) => {}
        Some(EntryOutcome::Unsupported { reason, .. }) => {
            // A rehearsal that could not exercise an effect the real
            // recovery performs says so — never missing (not damage), never
            // matched (not a fake pass).
            return row(&[
                ("path", JsonValue::from(path)),
                ("state", JsonValue::from(ENTRY_CANNOT_TELL)),
                ("kind", JsonValue::from("link")),
                (
                    "detail",
                    JsonValue::from(format!(
                        "the rehearsal could not exercise this link effect ({reason}); the platform, not the store, stopped the check"
                    )),
                ),
            ]);
        }
        _ => {
            // NotAttempted follows a Failed the rehearsal already refused
            // on; anything else here means the materializer changed without
            // teaching this read-back — the honest answer is cannot-tell.
            return row(&[
                ("path", JsonValue::from(path)),
                ("state", JsonValue::from(ENTRY_CANNOT_TELL)),
                ("kind", JsonValue::from("link")),
                (
                    "detail",
                    JsonValue::from("the link outcome was not recorded, so it cannot be checked"),
                ),
            ]);
        }
    }
    // The JS `readlink(full)`: one bare read_link on the authority-owned
    // scratch path — the same justified exception as the mode lstat (module
    // docs). The entry path is C5-validated and the terminal component is
    // never followed (A5).
    match std::fs::read_link(scratch.join(path)) {
        Ok(actual) => {
            let actual = actual.to_string_lossy().into_owned();
            if actual == claimed {
                row(&[
                    ("path", JsonValue::from(path)),
                    ("state", JsonValue::from(ENTRY_MATCHED)),
                    ("kind", JsonValue::from("link")),
                ])
            } else {
                row(&[
                    ("path", JsonValue::from(path)),
                    ("state", JsonValue::from(ENTRY_WRONG_BYTES)),
                    ("kind", JsonValue::from("link")),
                    ("expected", JsonValue::from(claimed)),
                    ("actual", JsonValue::from(actual.as_str())),
                    (
                        "detail",
                        JsonValue::from("the restored link points somewhere else"),
                    ),
                ])
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => row(&[
            ("path", JsonValue::from(path)),
            ("state", JsonValue::from(ENTRY_MISSING)),
            ("kind", JsonValue::from("link")),
            (
                "detail",
                JsonValue::from("the restore did not produce this link"),
            ),
        ]),
        Err(error) => row(&[
            ("path", JsonValue::from(path)),
            ("state", JsonValue::from(ENTRY_CANNOT_TELL)),
            ("kind", JsonValue::from("link")),
            (
                "detail",
                JsonValue::from(format!(
                    "{} reading the restored link",
                    checkpoint_format::os_code(&error)
                )),
            ),
        ]),
    }
}

/// A mode this platform cannot observe is not a mode that matched
/// (`modeVerdictFor`, `prove-verb.mjs:309-314`). The mode verdict never
/// changes the entry's state.
fn mode_verdict(
    entry_mode: Option<u32>,
    observed_mode: Option<u32>,
    mode_observable: bool,
) -> Vec<(&'static str, JsonValue)> {
    let Some(entry_mode) = entry_mode else {
        return vec![("mode", JsonValue::from("unclaimed"))];
    };
    if !mode_observable {
        return vec![("mode", JsonValue::from("unenforceable"))];
    }
    let actual = observed_mode.unwrap_or(0);
    if actual == (entry_mode & MODE_MASK) {
        vec![("mode", JsonValue::from("matched"))]
    } else {
        vec![
            ("mode", JsonValue::from("differs")),
            ("mode_expected", JsonValue::Int(entry_mode as i64)),
            ("mode_actual", JsonValue::Int(actual as i64)),
        ]
    }
}

/// The Node errno spelling a JS read-back would have carried for this
/// error. `CheckpointError::io` already puts the spelling in `code`; the
/// handle layer's typed refusals map onto the errno the equivalent JS
/// `lstat`/`open` would have hit (the same mapping verify makes for a
/// directory at an object path).
fn readback_code(error: &CheckpointError) -> String {
    if error.code == "fs/type-mismatch" {
        return match error.detail.get("actual").and_then(JsonValue::as_str) {
            Some("directory") => "EISDIR".to_string(),
            Some("non-directory component") => "ENOTDIR".to_string(),
            _ => error.code.to_string(),
        };
    }
    error.code.to_string()
}

/// `hash.slice(0, 12)` — UTF-16 unit slicing; hashes are ASCII, and an
/// absent claim is JS `String(undefined)`.
fn slice12(hash: Option<&str>) -> String {
    match hash {
        Some(hash) => hash.chars().take(12).collect(),
        None => "undefined".to_string(),
    }
}

/// One read-back row from (key, value) pairs in JS insertion order.
fn row(fields: &[(&'static str, JsonValue)]) -> JsonValue {
    let mut object = JsonObject::new();
    for (key, value) in fields {
        object.set(*key, value.clone());
    }
    JsonValue::Object(object)
}

/// The worst-per-entry tally (`prove-verb.mjs:387-391`), keys in JS order.
fn tally(rows: &[JsonValue]) -> JsonValue {
    let mut matched = 0i64;
    let mut wrong_bytes = 0i64;
    let mut missing = 0i64;
    let mut cannot_tell = 0i64;
    for row in rows {
        match row
            .as_object()
            .and_then(|row| row.get("state"))
            .and_then(JsonValue::as_str)
        {
            Some(ENTRY_MATCHED) => matched += 1,
            Some(ENTRY_WRONG_BYTES) => wrong_bytes += 1,
            Some(ENTRY_MISSING) => missing += 1,
            _ => cannot_tell += 1,
        }
    }
    JsonValue::Object(JsonObject::from([
        (ENTRY_MATCHED, JsonValue::Int(matched)),
        (ENTRY_WRONG_BYTES, JsonValue::Int(wrong_bytes)),
        (ENTRY_MISSING, JsonValue::Int(missing)),
        (ENTRY_CANNOT_TELL, JsonValue::Int(cannot_tell)),
    ]))
}

fn count_of(counts: &JsonValue, key: &str) -> i64 {
    counts
        .as_object()
        .and_then(|counts| counts.get(key))
        .and_then(JsonValue::as_int)
        .unwrap_or(0)
}

/// AND HOW DOES THIS DIFFER FROM WHAT I HAVE NOW (`compareTree`,
/// `prove-verb.mjs:365-385`): hash the live tree's copy of each entry. A
/// COUNT, not a diff — a file that cannot be read is counted apart from one
/// that differs, because "you have no such file" and "I could not look" are
/// not the same news about your tree. Links are not compared (the JS skips
/// them too).
///
/// The live tree is READ through a `RootedDir` like everything else. A
/// symlink at a manifest path is unreadable here where the JS follows it
/// and hashes the target (possibly outside the tree) — hardening per
/// FS-THREAT-MODEL C3, and only ever a count, never a verdict input.
fn compare_tree(manifest: &TreeManifest, root: &Path) -> Result<JsonValue, Error> {
    let root_path = lexical_resolve(root)?;
    let display = root_path.display().to_string();
    let file_entries = manifest
        .entries()
        .iter()
        .filter(|entry| matches!(entry, ManifestEntry::File { .. }))
        .count();
    let tree = match PlatformRootedDir::open(&root_path) {
        Ok(tree) => tree,
        Err(error) => {
            // The JS never opens the root itself; per-file `open` fails
            // ENOENT for a vanished root (every entry absent) and the raw
            // errno otherwise (every entry unreadable).
            let absent = matches!(error.code, "ENOENT" | "ENOTDIR");
            return Ok(JsonValue::Object(JsonObject::from([
                ("root", JsonValue::from(display.as_str())),
                ("same", JsonValue::Int(0)),
                ("differs", JsonValue::Int(0)),
                (
                    "absent",
                    JsonValue::Int(if absent { file_entries as i64 } else { 0 }),
                ),
                (
                    "unreadable",
                    JsonValue::Int(if absent { 0 } else { file_entries as i64 }),
                ),
            ])));
        }
    };
    let mut same = 0i64;
    let mut differs = 0i64;
    let mut absent = 0i64;
    let mut unreadable = 0i64;
    for entry in manifest.entries() {
        let ManifestEntry::File { path, hash, .. } = entry else {
            continue;
        };
        match tree.hash_file_streaming(path, ByteBudget::FILES_CONTENT) {
            Ok(Some((_, hashed))) if hash.as_deref() == Some(hashed.as_str()) => same += 1,
            Ok(Some(_)) => differs += 1,
            Ok(None) => absent += 1,
            Err(_) => unreadable += 1,
        }
    }
    Ok(JsonValue::Object(JsonObject::from([
        ("root", JsonValue::from(display.as_str())),
        ("same", JsonValue::Int(same)),
        ("differs", JsonValue::Int(differs)),
        ("absent", JsonValue::Int(absent)),
        ("unreadable", JsonValue::Int(unreadable)),
    ])))
}

const HEADLINE_PROVED: &str = "PROVED — every file came back byte-for-byte";
const HEADLINE_NOT_PROVED: &str = "NOT PROVED — the restore did not reproduce this checkpoint";
const HEADLINE_CANNOT_TELL: &str =
    "CANNOT TELL — some entries could not be checked, so nothing is being claimed";

/// `renderProve(result)` — the receipt, rendered FROM the result: one
/// derivation, terminal and GUI (`prove-verb.mjs:400-426`).
pub fn render_prove(result: &JsonValue) -> Vec<String> {
    let object = result.as_object();
    let get = |key: &str| object.and_then(|o| o.get(key));
    let state = get("state").and_then(JsonValue::as_str).unwrap_or("");
    let checkpoint = get("checkpoint").and_then(JsonValue::as_object);
    let serial = checkpoint
        .and_then(|c| c.get("short_serial"))
        .and_then(JsonValue::as_str)
        .map(str::to_string)
        .or_else(|| {
            checkpoint
                .and_then(|c| c.get("id"))
                .and_then(JsonValue::as_str)
                .map(|id| id.chars().take(12).collect())
        })
        .unwrap_or_default();
    let target = get("target").and_then(JsonValue::as_str).unwrap_or("");
    let kept = get("kept") == Some(&JsonValue::Bool(true));
    let temporary = get("temporary") == Some(&JsonValue::Bool(true));
    let entries = get("entries").and_then(JsonValue::as_object);
    let total = entries
        .and_then(|e| e.get("total"))
        .and_then(JsonValue::as_int)
        .unwrap_or(0);
    let bytes_read = entries
        .and_then(|e| e.get("bytes"))
        .and_then(JsonValue::as_int)
        .unwrap_or(0);

    let mut lines = vec![
        match state {
            PROVED => HEADLINE_PROVED.to_string(),
            NOT_PROVED => HEADLINE_NOT_PROVED.to_string(),
            PROVE_CANNOT_TELL => HEADLINE_CANNOT_TELL.to_string(),
            other => other.to_string(),
        },
        format!(
            "checkpoint {serial} restored into {target}{}",
            if kept {
                " (KEPT — delete it yourself)"
            } else if temporary {
                " (deleted after this run)"
            } else {
                ""
            }
        ),
        format!(
            "{total} manifest {}: {} matched, {} wrong bytes, {} missing, {} cannot-tell — {} read back and re-hashed",
            if total == 1 { "entry" } else { "entries" },
            count_of(get("counts").unwrap_or(&JsonValue::Null), ENTRY_MATCHED),
            count_of(get("counts").unwrap_or(&JsonValue::Null), ENTRY_WRONG_BYTES),
            count_of(get("counts").unwrap_or(&JsonValue::Null), ENTRY_MISSING),
            count_of(get("counts").unwrap_or(&JsonValue::Null), ENTRY_CANNOT_TELL),
            format_bytes(bytes_read),
        ),
    ];
    let empty: Vec<JsonValue> = Vec::new();
    let findings = get("findings")
        .and_then(JsonValue::as_array)
        .unwrap_or(&empty);
    if !findings.is_empty() {
        lines.push(String::new());
        for finding in findings.iter().take(ENTRY_SAMPLE) {
            let finding = finding.as_object();
            let state = finding
                .and_then(|f| f.get("state"))
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            let path = finding
                .and_then(|f| f.get("path"))
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            let detail = finding
                .and_then(|f| f.get("detail"))
                .and_then(JsonValue::as_str)
                .map(|detail| format!(" — {detail}"))
                .unwrap_or_default();
            lines.push(format!("  [{state}] {path}{detail}"));
        }
        if findings.len() > ENTRY_SAMPLE {
            lines.push(format!(
                "  ... and {} more (--json carries every one)",
                findings.len() - ENTRY_SAMPLE
            ));
        }
    }
    if let Some(tree) = get("tree").and_then(JsonValue::as_object) {
        let num = |key: &str| tree.get(key).and_then(JsonValue::as_int).unwrap_or(0);
        let unreadable = num("unreadable");
        lines.push(String::new());
        lines.push(format!(
            "against your working tree at {}: {} file(s) already identical, {} different, {} not there{} — checkpoint diff shows the lines",
            tree.get("root").and_then(JsonValue::as_str).unwrap_or(""),
            num("same"),
            num("differs"),
            num("absent"),
            if unreadable > 0 {
                format!(", {unreadable} unreadable")
            } else {
                String::new()
            },
        ));
    }
    lines.push(String::new());
    lines.push(
        match state {
            PROVED => "Nothing in your working tree was read for the restore and nothing there was written. This ran the same planner and executor `restore-files` runs, so what it proves is what will happen.",
            NOT_PROVED => "This checkpoint does NOT come back whole. `checkpoint verify` reads the store's objects and will say whether the bytes behind these entries are damaged or gone.",
            _ => "Nothing above says this checkpoint is damaged — it says these entries could not be checked here.",
        }
        .to_string(),
    );
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(path: &str, state: &str) -> JsonValue {
        row(&[
            ("path", JsonValue::from(path)),
            ("state", JsonValue::from(state)),
        ])
    }

    #[test]
    fn the_verdict_is_the_worst_per_entry_outcome() {
        let tally_of = |states: &[&str]| {
            tally(
                &states
                    .iter()
                    .map(|state| finding("x", state))
                    .collect::<Vec<_>>(),
            )
        };
        // wrong-bytes and missing both force not-proved; cannot-tell alone
        // is its own answer, never a rounded-down pass.
        assert!(count_of(&tally_of(&[ENTRY_MATCHED]), ENTRY_MATCHED) == 1);
        let counts = tally_of(&[ENTRY_MATCHED, ENTRY_CANNOT_TELL]);
        assert_eq!(count_of(&counts, ENTRY_CANNOT_TELL), 1);
        assert_eq!(count_of(&counts, ENTRY_WRONG_BYTES), 0);
        let counts = tally_of(&[ENTRY_CANNOT_TELL, ENTRY_MISSING, ENTRY_WRONG_BYTES]);
        assert_eq!(count_of(&counts, ENTRY_MISSING), 1);
        assert_eq!(count_of(&counts, ENTRY_WRONG_BYTES), 1);
    }

    #[test]
    fn mode_verdict_is_the_four_js_answers() {
        assert_eq!(
            mode_verdict(None, None, true),
            vec![("mode", JsonValue::from("unclaimed"))]
        );
        assert_eq!(
            mode_verdict(Some(0o755), None, false),
            vec![("mode", JsonValue::from("unenforceable"))]
        );
        assert_eq!(
            mode_verdict(Some(0o755), Some(0o755), true),
            vec![("mode", JsonValue::from("matched"))]
        );
        assert_eq!(
            mode_verdict(Some(0o755), Some(0o644), true),
            vec![
                ("mode", JsonValue::from("differs")),
                ("mode_expected", JsonValue::Int(0o755)),
                ("mode_actual", JsonValue::Int(0o644)),
            ]
        );
    }

    #[test]
    fn readback_code_maps_the_handle_refusals_onto_the_js_errnos() {
        let dir = checkpoint_format::error::refusal(
            "fs/type-mismatch",
            "x",
            JsonObject::from([("actual", JsonValue::from("directory"))]),
        );
        assert_eq!(readback_code(&dir), "EISDIR");
        let component = checkpoint_format::error::refusal(
            "fs/type-mismatch",
            "x",
            JsonObject::from([("actual", JsonValue::from("non-directory component"))]),
        );
        assert_eq!(readback_code(&component), "ENOTDIR");
        let io = CheckpointError::io(
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            "x",
            JsonObject::new(),
        );
        assert_eq!(readback_code(&io), "EACCES");
    }

    #[test]
    fn slice12_mirrors_the_js_detail_wording() {
        assert_eq!(slice12(Some("0123456789abcdef0000")), "0123456789ab");
        assert_eq!(slice12(None), "undefined");
    }

    #[test]
    fn render_prove_is_the_js_receipt_shape() {
        let result = JsonValue::Object(JsonObject::from([
            ("state", JsonValue::from(PROVED)),
            (
                "checkpoint",
                JsonValue::Object(JsonObject::from([
                    ("id", JsonValue::from("006a12dda325")),
                    ("short_serial", JsonValue::from("006a12dd")),
                ])),
            ),
            ("target", JsonValue::from("/tmp/prove-x")),
            ("kept", JsonValue::Bool(false)),
            ("temporary", JsonValue::Bool(true)),
            (
                "entries",
                JsonValue::Object(JsonObject::from([
                    ("total", JsonValue::Int(2)),
                    ("bytes", JsonValue::Int(23)),
                ])),
            ),
            (
                "counts",
                JsonValue::Object(JsonObject::from([
                    (ENTRY_MATCHED, JsonValue::Int(2)),
                    (ENTRY_WRONG_BYTES, JsonValue::Int(0)),
                    (ENTRY_MISSING, JsonValue::Int(0)),
                    (ENTRY_CANNOT_TELL, JsonValue::Int(0)),
                ])),
            ),
            ("findings", JsonValue::Array(vec![])),
            ("tree", JsonValue::Null),
        ]));
        let lines = render_prove(&result);
        assert_eq!(lines[0], HEADLINE_PROVED);
        assert_eq!(
            lines[1],
            "checkpoint 006a12dd restored into /tmp/prove-x (deleted after this run)"
        );
        assert_eq!(
            lines[2],
            "2 manifest entries: 2 matched, 0 wrong bytes, 0 missing, 0 cannot-tell — 23 B read back and re-hashed"
        );
        assert!(lines
            .last()
            .unwrap()
            .starts_with("Nothing in your working tree was read for the restore"));
    }
}
