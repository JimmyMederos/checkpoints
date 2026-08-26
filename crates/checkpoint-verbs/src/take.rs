//! `take_files` — `take` PULLS A FEW FILES FROM ANOTHER LINE (port of
//! frozen `take-verb.mjs`; oracle pins in GATE4-WAVE3-PLAN.md).
//!
//! ===== THE ONE RULE: A TAKE NEVER DELETES. =====
//!
//! A SELECTOR A USER TYPED IS NOT A CAPTURE — the checkpoint has no
//! opinion about the file sitting next to the one that was asked for.
//! The scoped plan has no reachable delete by construction (the shared
//! planner disarms deletes under ANY effective scope); absence of a
//! selected path is NAMED (`left_alone`) and never inferred as deletion
//! authority. The outcome prints the executor's own deleted count, so a
//! take that ever deleted anything would print a non-zero there.
//!
//! Overwriting is destroying, so take carries the whole heavy ceremony:
//! measured consequence first, a typed yes, and the pre-take tree
//! rescued onto its own head BEFORE the first byte is written.

use std::path::{Path, PathBuf};

use checkpoint_capture::ignore::IgnoreSet;
use checkpoint_format::{error, CheckpointError, JsonObject, JsonValue};
use checkpoint_history::lanes::{read_manifest, FILES_LANE};
use checkpoint_history::records::RecordStoreReader;
use checkpoint_restore::announce::{
    assess_delete_set, Announcement, Assessment, CapturedPaths, DeleteThresholds,
};
use checkpoint_restore::execute::{confirm_plan, execute_restore, ExecuteArgs, RestorePlan};
use checkpoint_restore::rescue::{witness_source, StoreRescue};
use checkpoint_restore::LiveTreeAuthority;
use checkpoint_store::Publisher;

use crate::plan::{
    build_restore_plan, captured_paths, floors_inside_root, in_selection, near_misses,
};

/// The rescue head's basis, so a pre-take rescue is named for what displaced it.
const RESCUE_BASIS: &str = "take";

fn refuse(
    code: &'static str,
    message: impl Into<String>,
    detail: JsonObject,
) -> checkpoint_format::CheckpointError {
    error::refusal(code, message, detail)
}

/// Flatten a history-crate error into the typed surface (same shape the
/// store's own verbs use): codes and messages are preserved verbatim.
fn flatten(err: checkpoint_history::error::Error) -> checkpoint_format::CheckpointError {
    match err {
        checkpoint_history::error::Error::Checkpoint(e) => e,
        checkpoint_history::error::Error::Io(io_err) => {
            CheckpointError::io(io_err, "store read", JsonObject::new())
        }
    }
}

/// What one `take_files` run did.
#[derive(Debug)]
pub struct TakeOutcome {
    pub dry_run: bool,
    /// The ref as given plus the resolved record id.
    pub from_ref: String,
    pub from_id: String,
    pub root: PathBuf,
    pub selectors: Vec<String>,
    /// Which manifest paths each selector matched.
    pub per_selector: Vec<(String, usize)>,
    /// The paths actually being taken.
    pub taking: Vec<String>,
    /// STATED AS A NUMBER on every result: "a take never deletes" is the
    /// sentence; this is the measurement (planner's own delete list).
    pub deletes: usize,
    /// THE EXECUTOR'S OWN COUNT (Wave-3 review P1): what the write pass
    /// ACTUALLY deleted. Zero on dry runs. A non-zero here means the
    /// never-deletes law broke upstream — printed, not hidden.
    pub executed_deleted: usize,
    pub left_alone: Vec<String>,
    pub sentence: String,
    pub lines: Vec<String>,
    pub announcement: Option<Announcement>,
    pub assessment: Option<Assessment>,
    pub rescue_ref: Option<String>,
    pub rescue_head: Option<String>,
    pub written: usize,
    pub verified: usize,
}

#[allow(clippy::too_many_arguments)]
pub fn take_files(
    publisher: &Publisher,
    reference: &str,
    root: Option<&Path>,
    paths: &[&str],
    yes: bool,
    confirm_unusual: bool,
    accept_different_root: bool,
    dry_run: bool,
    thresholds: DeleteThresholds,
) -> Result<TakeOutcome, checkpoint_format::CheckpointError> {
    if reference.is_empty() {
        return Err(refuse(
            "take/no-ref",
            "take needs the checkpoint or save file to take FROM — `checkpoint heads` lists them",
            JsonObject::new(),
        ));
    }
    // NO PATHS IS NOT "ALL PATHS". An empty selection could only mean the
    // whole tree, which is a different verb with a different contract.
    if paths.is_empty() {
        return Err(refuse(
            "take/no-paths",
            "take needs at least one path to take, after a `--` separator",
            JsonObject::from([(
                "recover",
                JsonValue::from(
                    "checkpoint take <ref> -- <path> [<path>...]   (the `--` is required: it is what makes a path a path and never a flag)",
                ),
            )]),
        ));
    }
    let target_root = match root {
        Some(r) => checkpoint_capture::walk::lexical_resolve(r),
        None => {
            return Err(refuse(
                "take/no-root",
                "take needs the root to take INTO; it is never inferred here",
                JsonObject::from([("ref", JsonValue::from(reference))]),
            ))
        }
    };
    let store_root = publisher.paths().root.clone();

    // RESOLVED ONCE, through the HEAD DOOR FIRST (JS store.resolve
    // resolves head names, then serials/ids). A ref resolved twice can
    // name two different records if a head moves under the verb; the
    // bytes we announce must be the bytes we write.
    let from_id = resolve_reference(publisher, reference)?;
    let record = RecordStoreReader::new(&publisher.paths().records_dir)
        .read(&from_id)
        .map_err(flatten)?;

    let blobs = checkpoint_cas::BlobReader::new(publisher.paths());
    let registry = checkpoint_history::lanes::LaneRegistryReader::engine_lanes();
    // THE FILES LANE OF THE CHECKPOINT BEING TAKEN FROM. No files is not
    // an error the caller made; only lane/absent is translated.
    let payload = match read_manifest(&blobs, &registry, &record, FILES_LANE).map_err(flatten) {
        Ok(p) => p,
        Err(e) => {
            if e.code == "lane/absent" {
                return Err(refuse(
                    "take/no-files-lane",
                    format!("{reference} ({}) carries no files lane, so there are no files in it to take", short_id(from_id.as_str())),
                    JsonObject::from([
                        ("ref", JsonValue::from(reference)),
                        ("checkpoint", JsonValue::from(from_id.as_str())),
                        ("recover", JsonValue::from("`checkpoint show <ref>` lists the lanes a checkpoint holds")),
                    ]),
                ));
            }
            return Err(e);
        }
    };

    let floor_paths = state_floors(&blobs, &registry, &record, &target_root);
    let selectors = normalize_selectors(paths, &target_root, &store_root, &floor_paths)?;
    let selection = select_entries(&payload, &selectors)?;

    // THE SCOPED PAYLOAD IS THE ONE THE PLANNER SEES — an entry that is
    // not selected is not written by any code path, and the scope also
    // disarms the delete branch by construction.
    // ACQUIRE FIRST (Wave-3 review P1): the plan is derived from the SAME
    // witnessed directory execution will own.
    let authority = open_authority(&target_root)?;
    let mut planned = build_restore_plan(
        publisher,
        &payload,
        &target_root,
        &authority,
        Some(&store_root),
        floor_paths.clone(),
        Some(selectors.clone()),
        accept_different_root,
    )?;

    // Tip witness when a head currently names the taken-from record; raw
    // serial/id takes pin nothing (JS pins no tip either — the plan
    // digest is the binding).
    planned.plan.source_tip = head_witness(publisher, reference, from_id.as_str())?;

    let plan: &RestorePlan = &planned.plan;

    // The consequence, measured by the same derivation the dry run prints.
    let captured = captured_paths(publisher);
    let args = ExecuteArgs {
        control_dir: store_root.join("restore"),
        resume: false,
        dry_run: true,
    };
    let preview = execute_restore(
        &authority,
        plan,
        &args,
        None,
        None::<&StoreRescue>,
        Some(&blobs),
        Some(&captured),
        thresholds,
    )?;
    let announcement = preview.announcement;
    let assessment = assess_delete_set(&announcement, Some(&captured), thresholds);

    let sentence = take_sentence(
        reference,
        &target_root,
        selection.taking.len(),
        &announcement,
    );

    if dry_run {
        let mut lines = render_take(
            reference,
            &target_root,
            &selectors,
            selection.taking.len(),
            plan.delete_paths.len(),
            &planned.left_alone,
            &announcement,
            &assessment,
        );
        lines.push(String::new());
        lines.push("nothing was changed — this was a dry run".to_string());
        return Ok(TakeOutcome {
            dry_run: true,
            from_ref: reference.to_string(),
            from_id: from_id.as_str().to_string(),
            root: target_root,
            selectors,
            per_selector: selection.per_selector,
            taking: selection.taking,
            deletes: plan.delete_paths.len(),
            executed_deleted: 0,
            left_alone: planned.left_alone,
            sentence,
            lines,
            announcement: Some(announcement),
            assessment: Some(assessment),
            rescue_ref: None,
            rescue_head: None,
            written: 0,
            verified: 0,
        });
    }

    // ONE FLAG FOR A CROSS-ROOT TAKE. SCOPED TO THE RUN IT DESCRIBES: the
    // waiver needs the planner's own answer that the roots really differ
    // — on a same-root take the flag is a no-op and the ceremony STANDS.
    let cross_root_intent_stated = plan.root_override.is_some() && accept_different_root;
    if !yes && !cross_root_intent_stated {
        // destructive is a property of THIS tree at THIS instant, not of
        // the verb: a take with nothing to overwrite still asks — and the
        // flag rides INSIDE the consequence, as the oracle shapes it.
        let destructive = announcement.overwrite_count() > 0;
        return Err(refuse(
            "ceremony/confirmation-required",
            sentence.clone(),
            ceremony_detail(
                "take",
                &sentence,
                reference,
                &target_root,
                &selection.taking,
                destructive,
                &announcement,
                &assessment,
                Some(&captured),
            )?,
        ));
    }

    // THE RESCUE COVERS EVERYTHING AT RISK, and its ignore set is the
    // SOURCE checkpoint's rather than this tree's: the only paths a take
    // can destroy are paths in the source manifest, and a path in that
    // manifest was by construction not ignored when it was captured.
    let token = confirm_plan(
        &authority,
        plan,
        Some(&captured),
        thresholds,
        confirm_unusual,
    )?;
    let rescue = StoreRescue {
        store_root: store_root.clone(),
        basis: RESCUE_BASIS.to_string(),
        floor_paths: plan.floor_paths.clone(),
        ignore: Some(payload_ignore_set(&payload)?),
    };
    let real_args = ExecuteArgs {
        control_dir: store_root.join("restore"),
        resume: false,
        dry_run: false,
    };
    let taken = execute_restore(
        &authority,
        plan,
        &real_args,
        Some(&token),
        Some(&rescue),
        Some(&blobs),
        Some(&captured),
        thresholds,
    )?;

    let mut lines = vec![
        format!(
            "rescued the pre-take tree as checkpoint {} BEFORE writing anything",
            taken.rescue_ref.clone().unwrap_or_default()
        ),
        format!(
            "took {} file(s) from {} ({} of them OVERWRITING {} bytes of changed content), {} already matched",
            taken.written.len(),
            format_args!("\"{reference}\" ({})", short_id(from_id.as_str())),
            announcement.overwrite_count(),
            announcement.overwrite_bytes(),
            taken.verified.len()
        ),
        // SAID ON THE RUN THAT DID IT, not only in the plan nobody re-reads.
        format!(
            "deleted {} file(s) — a take never deletes{}",
            taken.deleted.len(),
            if planned.left_alone.is_empty() {
                String::new()
            } else {
                format!(
                    "; {} file(s) in the paths you named are not in that checkpoint and were LEFT ALONE",
                    planned.left_alone.len()
                )
            }
        ),
    ];
    for row in &planned.left_alone {
        lines.push(format!(
            "-- {row} is here and NOT in that checkpoint — left alone (`restore-files` is the verb that makes a whole tree match)"
        ));
    }
    Ok(TakeOutcome {
        dry_run: false,
        from_ref: reference.to_string(),
        from_id: from_id.as_str().to_string(),
        root: target_root,
        selectors,
        per_selector: selection.per_selector,
        taking: selection.taking,
        deletes: plan.delete_paths.len(),
        executed_deleted: taken.deleted.len(),
        left_alone: planned.left_alone,
        sentence,
        lines,
        announcement: Some(announcement),
        assessment: Some(assessment),
        rescue_ref: taken.rescue_ref,
        rescue_head: taken.rescue_head,
        written: taken.written.len(),
        verified: taken.verified.len(),
    })
}

struct Selection {
    per_selector: Vec<(String, usize)>,
    /// The manifest paths being taken (sorted).
    taking: Vec<String>,
}

/// Turn what the user typed into manifest-shaped relative paths.
///
/// THREE refusals, each naming a different mistake: outside the root is
/// not a path in this tree at all; inside a protected boundary is one
/// this engine never writes; (in select) a path the checkpoint does not
/// hold.
fn normalize_selectors(
    paths: &[&str],
    target_root: &Path,
    store_root: &Path,
    floor_paths: &[PathBuf],
) -> Result<Vec<String>, checkpoint_format::CheckpointError> {
    let mut selectors: Vec<String> = Vec::new();
    for raw in paths {
        let text = raw.trim().trim_end_matches(['/', '\\']);
        if text.is_empty() {
            continue;
        }
        // JS path.resolve(targetRoot, text): an ABSOLUTE input REPLACES
        // the base, so it lands wherever it points — outside this take.
        let resolved: PathBuf = if Path::new(text).is_absolute() {
            PathBuf::from(text)
        } else {
            let joined = format!("{}/{}", target_root.display(), text);
            checkpoint_capture::walk::lexical_resolve(Path::new(&joined))
        };
        let rel = match resolved.strip_prefix(target_root) {
            Ok(rel) => rel.to_string_lossy().to_string(),
            Err(_) => return Err(refuse(
                "take/path-outside-root",
                format!(
                    "{raw} is not inside {}, so it is not a path this take could write",
                    target_root.display()
                ),
                JsonObject::from([
                    ("path", JsonValue::from(*raw)),
                    ("root", JsonValue::from(target_root.display().to_string())),
                    (
                        "recover",
                        JsonValue::from(
                            "name paths relative to the root you are taking into, or pass --root",
                        ),
                    ),
                ]),
            )),
        };
        // `resolved` rather than the raw text: a boundary is a PLACE, and
        // the same check the plan and the executor make decides here.
        let boundary = lexical_boundary(store_root, floor_paths, target_root, &resolved);
        if let Some(b) = boundary {
            return Err(refuse(
                "take/path-in-boundary",
                format!(
                    "{raw} is inside a protected boundary ({b}) and this engine never writes there"
                ),
                JsonObject::from([
                    ("path", JsonValue::from(*raw)),
                    ("boundary", JsonValue::from(b)),
                ]),
            ));
        }
        let normalized = rel.replace('\\', "/");
        if !selectors.contains(&normalized) {
            selectors.push(normalized);
        }
    }
    if selectors.is_empty() {
        return Err(refuse(
            "take/no-paths",
            "every path given to take was empty",
            JsonObject::new(),
        ));
    }
    Ok(selectors)
}

/// Lexical protected-place verdict over the resolved candidate (store root
/// → floors → `.git` segments), matching capture-side ordering.
fn lexical_boundary(
    store_root: &Path,
    floor_paths: &[PathBuf],
    root: &Path,
    resolved: &Path,
) -> Option<String> {
    if let Ok(rest) = resolved.strip_prefix(store_root) {
        if !rest.as_os_str().is_empty() || resolved == store_root && store_root.starts_with(root) {
            return Some("checkpoint-store".to_string());
        }
    }
    for floor in floor_paths {
        if resolved == floor || resolved.starts_with(floor) {
            return Some("state-lane-floor".to_string());
        }
    }
    // Scan RELATIVE segments only (JS scans path.relative(root, resolved)):
    // an ancestor directory literally named .git above the project must
    // never make every selector refuse.
    if let Ok(rel) = resolved.strip_prefix(root) {
        for component in rel.components() {
            if component.as_os_str().to_string_lossy() == ".git" {
                return Some(".git".to_string());
            }
        }
    }
    None
}

fn payload_entry_paths(payload: &JsonValue) -> Vec<String> {
    match payload {
        JsonValue::Object(obj) => match obj.get("entries") {
            Some(JsonValue::Array(rows)) => rows
                .iter()
                .filter_map(|row| match row {
                    JsonValue::Object(o) => match o.get("path") {
                        Some(JsonValue::Str(p)) => Some(p.clone()),
                        _ => None,
                    },
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// Which manifest paths the selectors name — and a REFUSAL for any
/// selector that names none. A selector matching nothing is a typo or the
/// wrong ref; doing nothing quietly would leave a take reporting success
/// having taken three of the four files it was asked for. The near-miss
/// list is why this is a door rather than a wall.
fn select_entries(
    payload: &JsonValue,
    selectors: &[String],
) -> Result<Selection, checkpoint_format::CheckpointError> {
    let all_paths = payload_entry_paths(payload);
    let mut per_selector: Vec<(String, usize)> = Vec::new();
    let mut taking: Vec<String> = Vec::new();
    let mut empty: Vec<(String, Vec<String>)> = Vec::new();
    for selector in selectors {
        let matched: Vec<&String> = all_paths
            .iter()
            .filter(|p| in_selection(std::slice::from_ref(selector), p))
            .collect();
        per_selector.push((selector.clone(), matched.len()));
        if matched.is_empty() {
            empty.push((selector.clone(), near_misses(&all_paths, selector)));
            continue;
        }
        for path in matched {
            if !taking.contains(path) {
                taking.push(path.clone());
            }
        }
    }
    if !empty.is_empty() {
        let names: Vec<String> = empty
            .iter()
            .map(|(s, _)| {
                if s.is_empty() {
                    ".".to_string()
                } else {
                    s.clone()
                }
            })
            .collect();
        let recover = if empty.iter().any(|(_, near)| !near.is_empty()) {
            let suggestions: Vec<String> = empty
                .iter()
                .flat_map(|(_, near)| near.iter().cloned())
                .take(5)
                .collect();
            format!("did you mean: {}", suggestions.join(", "))
        } else {
            "`checkpoint show <ref> --json` lists what that checkpoint holds".to_string()
        };
        return Err(refuse(
            "take/path-not-in-checkpoint",
            format!(
                "{} path(s) you asked for are not in that checkpoint: {}",
                empty.len(),
                names.join(", ")
            ),
            JsonObject::from([("recover", JsonValue::from(recover))]),
        ));
    }
    taking.sort();
    Ok(Selection {
        per_selector,
        taking,
    })
}

fn open_authority(root: &Path) -> Result<LiveTreeAuthority, checkpoint_format::CheckpointError> {
    let rooted = checkpoint_fs::PlatformRootedDir::open(root)
        .map_err(|e| refuse("verbs/open-failed", e.to_string(), JsonObject::new()))?;
    LiveTreeAuthority::from_rooted(rooted, root)
        .map_err(|e| refuse("verbs/open-failed", e.to_string(), JsonObject::new()))
}

/// JS store.resolve parity: a HEAD NAME first, then a record id / hex
/// serial prefix.
fn resolve_reference(
    publisher: &Publisher,
    reference: &str,
) -> Result<checkpoint_format::RecordId, checkpoint_format::CheckpointError> {
    use checkpoint_history::heads::HeadStoreReader;
    let reader = HeadStoreReader::new(
        &publisher.paths().heads_dir,
        &publisher.paths().current_file,
    );
    if reader.exists(reference).map_err(flatten)? {
        let head = reader.read(reference).map_err(flatten)?;
        let id = json_field_str(&head, "checkpoint_id").ok_or_else(|| {
            refuse(
                "take/bad-ref",
                format!("head \"{reference}\" carries no checkpoint_id"),
                JsonObject::new(),
            )
        })?;
        return checkpoint_format::RecordId::new(&id)
            .map_err(|e| refuse("take/bad-ref", e.to_string(), JsonObject::new()));
    }
    RecordStoreReader::new(&publisher.paths().records_dir)
        .resolve(reference)
        .map_err(flatten)
}

/// `<head>@<record-id>` when a head currently names the resolved record;
/// `None` for raw serial/id takes (JS take pins no tip).
fn head_witness(
    publisher: &Publisher,
    reference: &str,
    resolved_id: &str,
) -> Result<Option<String>, checkpoint_format::CheckpointError> {
    use checkpoint_history::heads::HeadStoreReader;
    let reader = HeadStoreReader::new(
        &publisher.paths().heads_dir,
        &publisher.paths().current_file,
    );
    if !reader.exists(reference).map_err(flatten)? {
        return Ok(None);
    }
    let head = reader.read(reference).map_err(flatten)?;
    let points_here = json_field_str(&head, "checkpoint_id").is_some_and(|id| id == resolved_id);
    if points_here {
        Ok(Some(witness_source(&publisher.paths().root, reference)?))
    } else {
        Ok(None)
    }
}

fn state_floors(
    blobs: &checkpoint_cas::BlobReader,
    registry: &checkpoint_history::lanes::LaneRegistryReader,
    record: &checkpoint_format::records::CheckpointRecord,
    target_root: &Path,
) -> Vec<PathBuf> {
    // HANDLER: fails-safe-by-design — a checkpoint without a state lane
    // declares no floors.
    match read_manifest(
        blobs,
        registry,
        record,
        checkpoint_history::lanes::STATE_LANE,
    ) {
        Ok(state_payload) => {
            let rows = match &state_payload {
                JsonValue::Object(o) => match o.get("floors") {
                    Some(JsonValue::Array(a)) => a.clone(),
                    _ => Vec::new(),
                },
                _ => Vec::new(),
            };
            floors_inside_root(target_root, &rows)
        }
        Err(_) => Vec::new(),
    }
}

fn payload_ignore_set(
    payload: &JsonValue,
) -> Result<IgnoreSet, checkpoint_format::CheckpointError> {
    let obj = match payload.as_object() {
        Some(o) => o,
        _ => {
            return Err(refuse(
                "take/bad-payload",
                "files lane payload is not an object",
                JsonObject::new(),
            ))
        }
    };
    let ignore = match obj.get("ignore") {
        Some(JsonValue::Object(i)) => i,
        _ => {
            return Err(refuse(
                "take/no-ignore-set",
                "files lane carries no ignore set",
                JsonObject::new(),
            ))
        }
    };
    let source = match ignore.get("source") {
        Some(JsonValue::Str(s)) => Some(s.clone()),
        _ => None,
    };
    let patterns = match ignore.get("patterns") {
        Some(JsonValue::Array(rows)) => rows
            .iter()
            .filter_map(|row| match row {
                JsonValue::Str(p) => Some(p.clone()),
                _ => None,
            })
            .collect(),
        _ => {
            return Err(refuse(
                "take/no-ignore-set",
                "ignore set carries no patterns array",
                JsonObject::new(),
            ))
        }
    };
    Ok(IgnoreSet { source, patterns })
}

fn json_field_str(value: &JsonValue, key: &str) -> Option<String> {
    match value.as_object()?.get(key) {
        Some(JsonValue::Str(s)) => Some(s.clone()),
        _ => None,
    }
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// ONE SENTENCE CARRYING THE WHOLE CONSEQUENCE (byte-exact port of
/// take-verb.mjs:367-387). The no-delete promise is IN the sentence,
/// because the reader deciding whether to type yes is reading this line.
pub fn take_sentence(
    reference: &str,
    root: &Path,
    taking: usize,
    announcement: &Announcement,
) -> String {
    let overwrites = announcement.overwrite_count();
    let overwrite_bytes = announcement.overwrite_bytes();
    let writes = (announcement.creates.len() + announcement.relinks.len()) as u64;
    // BYTE-EXACT against take-verb.mjs:382-386 — one clause for both
    // create and relink counts, exactly as the oracle prints them.
    format!(
        "Taking {taking} file(s) out of \"{reference}\" into {}. \
         {writes} will be written where nothing is now and {overwrites} will OVERWRITE \
         {overwrite_bytes} bytes of content that is there today. NOTHING IS DELETED by a take. \
         The tree you have right now is rescued onto its own head BEFORE anything is written.",
        root.display()
    )
}

/// The plan as lines — take's own voice over the SAME announcement object
/// `restore-files` renders (port of take-verb.mjs:398-465). Not
/// `render_announcement`: that opens with the delete count, and for a
/// take the true value is always 0.
#[allow(clippy::too_many_arguments)]
pub fn render_take(
    reference: &str,
    root: &Path,
    selectors: &[String],
    taking: usize,
    planned_deletes: usize,
    left_alone: &[String],
    announcement: &Announcement,
    assessment: &Assessment,
) -> Vec<String> {
    let overwrites = announcement.overwrite_count();
    let overwrite_bytes = announcement.overwrite_bytes();
    let mut lines = vec![format!(
        "Taking {taking} file(s) out of \"{reference}\" into {}, matching: {}",
        root.display(),
        selectors
            .iter()
            .map(|s| if s.is_empty() {
                ".".to_string()
            } else {
                s.clone()
            })
            .collect::<Vec<_>>()
            .join(", ")
    )];
    if overwrites > 0 {
        lines.push(format!(
            "This take will DESTROY {overwrites} file(s), {overwrite_bytes} bytes:"
        ));
        lines.push(format!(
            "  OVERWRITE {overwrites} file(s), {overwrite_bytes} bytes — these paths are here already with different content, and it is REPLACED."
        ));
    } else {
        lines.push(
            "This take destroys nothing: no path it writes has content here that differs."
                .to_string(),
        );
    }
    for row in &announcement.overwrites {
        lines.push(format!(
            "  overwrite {} ({} bytes lost{}, {} bytes taken)",
            row.path,
            row.bytes_at_risk,
            if row.is_link {
                ", a link replaced by a file"
            } else {
                ""
            },
            row.new_size
                .map(|n| n.to_string())
                .unwrap_or_else(|| "?".to_string())
        ));
    }
    // THE PROMISE, MEASURED RATHER THAN ASSERTED: reads the plan's own
    // delete list, so a take that had somehow acquired one would print
    // the count instead of the promise.
    lines.push(if planned_deletes == 0 {
        format!(
            "DELETING NOTHING: {planned_deletes} file(s) will be removed. A take only ever writes the paths you named."
        )
    } else {
        format!(
            "!! {planned_deletes} file(s) would be DELETED — a take must never delete and this plan says otherwise; refusing is the only safe reading"
        )
    });
    // The other half of the promise: what it is NOT doing for you, by name.
    for row in left_alone.iter().take(10) {
        lines.push(format!(
            "-- {row} is here and NOT in that checkpoint — left alone (`restore-files` is the verb that makes a whole tree match)"
        ));
    }
    if left_alone.len() > 10 {
        lines.push(format!(
            "-- ...and {} more left alone",
            left_alone.len() - 10
        ));
    }
    for row in &announcement.blocked_writes {
        lines.push(format!(
            "!! {} is a DIRECTORY where the checkpoint records a file — this take will REFUSE rather than remove a tree",
            row.path
        ));
    }
    for row in &announcement.write_refused {
        lines.push(format!(
            "!! {} now resolves {} and will NOT be written",
            row.path,
            match &row.kind {
                checkpoint_restore::announce::RefusalKind::OutsideRoot(resolved) => {
                    format!("OUTSIDE the root ({})", resolved.display())
                }
                checkpoint_restore::announce::RefusalKind::Boundary { boundary, resolved } => {
                    format!(
                        "INSIDE a protected boundary ({boundary}) ({})",
                        resolved.display()
                    )
                }
                checkpoint_restore::announce::RefusalKind::ContentUnmeasurableButWritable(_) => {
                    "where content could not be measured".to_string()
                }
                checkpoint_restore::announce::RefusalKind::StructuralRefusal(e) => {
                    format!("where execution would refuse ({})", e.code)
                }
            }
        ));
    }
    for row in &announcement.inert_by_boundary {
        lines.push(format!(
            "-- skipped: protected boundary — {} is in the checkpoint but will NOT be written ({})",
            row.0, row.1
        ));
    }
    if let Some(override_row) = &announcement.root_override {
        // THE LOUDEST LINE — the ordinary case for this verb, because two
        // worktrees have two absolute paths by definition.
        let expected: String = override_row.expected_root_id.chars().take(12).collect();
        let actual: String = override_row.actual_root_id.chars().take(12).collect();
        lines.push(format!(
            "!! DIFFERENT ROOT: this checkpoint was captured for another directory ({expected}...) and you have accepted taking from it into {} ({actual}...).",
            root.display()
        ));
    }
    for reason in &assessment.reasons {
        lines.push(format!("!! UNUSUAL: {}", reason.1));
    }
    lines.push(format!(
        "Writing {} new file(s), {} link(s); {} already match and will not be touched.",
        announcement.creates.len(),
        announcement.relinks.len(),
        announcement.verified_count
    ));
    lines
}

/// The FULL machine contract (take-verb.mjs:151-168): sentence, from,
/// root, destructive INSIDE the consequence, the taking list, and the
/// complete measured announcement + assessment.
#[allow(clippy::too_many_arguments)]
fn ceremony_detail(
    verb: &str,
    sentence: &str,
    reference: &str,
    root: &Path,
    taking: &[String],
    destructive: bool,
    announcement: &Announcement,
    assessment: &Assessment,
    captured: Option<&CapturedPaths>,
) -> Result<JsonObject, checkpoint_format::CheckpointError> {
    let announcement_obj = crate::consequence_wrap::announcement(announcement)?;
    let assessment_obj = crate::consequence_wrap::assessment(assessment, captured)?;
    let str = |v: &str| JsonValue::Str(v.to_string());
    Ok(JsonObject::from([
        ("verb", str(verb)),
        (
            "consequence",
            JsonValue::Object(JsonObject::from([
                ("verb", str(verb)),
                ("sentence", str(sentence)),
                ("from", str(reference)),
                ("root", str(&root.display().to_string())),
                // A take with nothing to overwrite destroys nothing — and
                // it still asks: "harmless right now" is a property of
                // THIS tree at THIS instant, not of the verb.
                ("destructive", JsonValue::Bool(destructive)),
                (
                    "taking",
                    JsonValue::Array(taking.iter().map(|p| str(p)).collect()),
                ),
                ("announcement", announcement_obj),
                ("assessment", assessment_obj),
                // Capture provenance is unwired this wave (declared pin).
                ("capture_notices", JsonValue::Array(vec![])),
            ])),
        ),
        ("confirm_with", str("confirm: true (CLI: --yes)")),
        (
            "recover",
            str(&format!(
                "run `checkpoint take {reference} --dry-run -- <paths>` first — it prints the whole plan and touches nothing"
            )),
        ),
    ]))
}
