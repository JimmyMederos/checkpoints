//! `load_save_file` — `load` PUTS THE FILES BACK (port of frozen
//! `load-verb.mjs`; oracle pins in GATE4-WAVE3-PLAN.md).
//!
//! THE ORDER IS FILES-THEN-POINTER, chosen by which failure is
//! survivable: a failed pointer move leaves the TREE at the save point
//! with `current` still on the old head — nothing lost, the rescue head
//! holds the pre-load tree, and re-running load is idempotent. The
//! reverse order reintroduces H8 (the picker naming a tree that was
//! never written).
//!
//! The composition sits ABOVE the store (the store lock is not
//! reentrant): each step takes the lock for its own duration — rescue,
//! then the executor's project-tree phases, then the pointer verb.

use std::path::Path;

use checkpoint_capture::ignore::IgnoreSet;
use checkpoint_format::{error, CheckpointError, JsonObject, JsonValue, RecordId};
use checkpoint_history::heads::{CurrentHead, HeadStoreReader};
use checkpoint_history::lanes::{read_manifest, FILES_LANE, STATE_LANE};
use checkpoint_history::records::{EntryState, RecordStoreReader};
use checkpoint_restore::announce::{
    assess_delete_set, render_announcement, Announcement, Assessment, CapturedPaths,
    DeleteThresholds,
};
use checkpoint_restore::execute::{confirm_plan, execute_restore, ExecuteArgs};
use checkpoint_restore::rescue::{witness_source, StoreRescue};
use checkpoint_restore::LiveTreeAuthority;
use checkpoint_store::verbs::{load_head, LoadArgs};
use checkpoint_store::Publisher;

use crate::plan::{build_restore_plan, captured_paths, floors_inside_root, PlannedRestore};

/// The rescue head's basis, so a pre-load rescue is named for what displaced it.
const RESCUE_BASIS: &str = "load";

/// A loud-or-quiet note riding back beside the outcome (JS notice shape).
#[derive(Debug, Clone)]
pub struct Notice {
    pub level: &'static str,
    pub code: &'static str,
    pub message: String,
}

/// What the files half of a load could be — THREE states, because
/// collapsing them is how a load reports a tree it never wrote:
///
/// - [`FilesHalf::Restored`] — the checkpoint carries a files lane and it
///   was planned against the live root;
/// - [`FilesHalf::Absent`] — no files lane; nothing to put back, the tree
///   is deliberately not touched;
/// - [`FilesHalf::CannotTell`] — the tip record's bytes are gone (pruned),
///   so whether it ever held a files lane is UNKNOWABLE from here.
///
/// `Absent` and `CannotTell` are the same OUTCOME (tree untouched) and
/// different FACTS: absent is not unreadable.
pub enum FilesHalf {
    Restored(Box<RestoredFiles>),
    Absent { notice: Notice },
    CannotTell { notice: Notice },
}

/// The restored-half bundle: the planned restore PLUS the source
/// capture's own ignore set (the rescue covers exactly what the manifest
/// could touch).
#[derive(Debug)]
pub struct RestoredFiles {
    pub planned: PlannedRestore,
    pub ignore: IgnoreSet,
}

impl FilesHalf {
    pub fn state(&self) -> &'static str {
        match self {
            FilesHalf::Restored(_) => "restored",
            FilesHalf::Absent { .. } => "absent",
            FilesHalf::CannotTell { .. } => "cannot-tell",
        }
    }

    pub fn notice(&self) -> Option<&Notice> {
        match self {
            FilesHalf::Restored(_) => None,
            FilesHalf::Absent { notice } | FilesHalf::CannotTell { notice } => Some(notice),
        }
    }
}

/// What one `load_save_file` run did.
#[derive(Debug)]
pub struct LoadOutcome {
    pub dry_run: bool,
    pub name: String,
    pub previous: Option<String>,
    /// The tip pinned BEFORE anything was planned.
    pub pinned_tip: String,
    pub files_state: &'static str,
    /// Set when this run moved the pointer onto `name`.
    pub current: Option<String>,
    pub notices: Vec<Notice>,
    pub sentence: Option<String>,
    pub lines: Vec<String>,
    pub announcement: Option<Announcement>,
    pub assessment: Option<Assessment>,
    pub rescue_ref: Option<String>,
    pub rescue_head: Option<String>,
    /// Executor's own numbers on the real run (empty on dry runs).
    pub deleted: Vec<String>,
    pub written: Vec<String>,
    pub verified: Vec<String>,
}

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

fn heads_reader(publisher: &Publisher) -> HeadStoreReader {
    HeadStoreReader::new(
        &publisher.paths().heads_dir,
        &publisher.paths().current_file,
    )
}

fn records_reader(publisher: &Publisher) -> RecordStoreReader {
    RecordStoreReader::new(&publisher.paths().records_dir)
}

fn json_field_str(value: &JsonValue, key: &str) -> Option<String> {
    match value.as_object()?.get(key) {
        Some(JsonValue::Str(s)) => Some(s.clone()),
        _ => None,
    }
}

fn current_name(current: &CurrentHead) -> Option<String> {
    match current {
        CurrentHead::Name(value) => json_field_str(value, "name"),
        _ => None,
    }
}

fn open_authority(root: &Path) -> Result<LiveTreeAuthority, checkpoint_format::CheckpointError> {
    let rooted = checkpoint_fs::PlatformRootedDir::open(root)
        .map_err(|e| refuse("verbs/open-failed", e.to_string(), JsonObject::new()))?;
    LiveTreeAuthority::from_rooted(rooted, root)
        .map_err(|e| refuse("verbs/open-failed", e.to_string(), JsonObject::new()))
}

/// Load a save file: restore its files, THEN move `current` onto it.
///
/// `yes` gates the whole act, once. The files half computes its own
/// consequence (the same derivation the dry run prints) and refuses until
/// confirmed; a checkpoint with no files lane falls through to the store
/// pointer verb's own ceremony, so exactly one yes is needed on either
/// path and there is never a second prompt.
#[allow(clippy::too_many_arguments)]
pub fn load_save_file<F>(
    publisher: &Publisher,
    now: F,
    name: &str,
    root: Option<&Path>,
    expect_tip: Option<&str>,
    yes: bool,
    confirm_unusual: bool,
    accept_different_root: bool,
    dry_run: bool,
    thresholds: DeleteThresholds,
) -> Result<LoadOutcome, checkpoint_format::CheckpointError>
where
    F: Fn() -> u64 + Send + Sync + Clone + 'static,
{
    if name.is_empty() {
        return Err(refuse(
            "load/no-head",
            "load needs the name of a save file — `checkpoint heads` lists them",
            JsonObject::new(),
        ));
    }

    let store_root = publisher.paths().root.clone();
    let reader = heads_reader(publisher);
    let head = reader.read(name).map_err(flatten)?;
    let previous = current_name(&reader.current().map_err(flatten)?);

    // THE TIP IS PINNED BEFORE ANYTHING IS PLANNED, whether or not the
    // caller passed one. The caller's own expect_tip is checked FIRST, so
    // a stale pick refuses while it is still free.
    let pinned_tip = json_field_str(&head, "checkpoint_id").ok_or_else(|| {
        refuse(
            "load/bad-head",
            format!("head \"{name}\" carries no checkpoint_id"),
            JsonObject::new(),
        )
    })?;
    let record_id = RecordId::new(&pinned_tip)
        .map_err(|e| refuse("load/bad-head", e.to_string(), JsonObject::new()))?;
    if let Some(expected) = expect_tip.filter(|e| !e.is_empty()) {
        let expected_id = records_reader(publisher)
            .resolve(expected)
            .map_err(flatten)?;
        checkpoint_format::heads::assert_tip_unmoved(
            name,
            Some(expected_id.as_str()),
            Some(&pinned_tip),
        )?;
    }

    // ACQUIRE FIRST (Wave-3 review P1): planning observes through THIS
    // handle, so the plan belongs to the directory execution will own.
    let target_root_for_open = root.map(checkpoint_capture::walk::lexical_resolve);
    let authority = match &target_root_for_open {
        Some(r) => Some(open_authority(r)?),
        None => None,
    };
    let files = prepare_files(
        publisher,
        name,
        &record_id,
        root,
        authority.as_ref(),
        accept_different_root,
    )?;

    if !matches!(files, FilesHalf::Restored(_)) {
        // POINTER-ONLY, AND IT SAYS SO. The pointer verb owns the ceremony
        // on this path — one verb, one confirmation — and the reason the
        // tree was not touched rides back as a notice rather than silence.
        // THE PIN IS NOT CARRIED ONTO THIS PATH: nothing was written here,
        // and an automatic pin turned a load onto a pruned tip into a
        // refusal when records.resolve refuses collected ids.
        let notice = files.notice().cloned();
        let files_state = files.state();
        if dry_run {
            return Ok(LoadOutcome {
                dry_run: true,
                name: name.to_string(),
                previous: previous.clone(),
                pinned_tip,
                files_state,
                current: None,
                notices: notice.iter().cloned().collect(),
                sentence: None,
                lines: vec![
                    format!(
                        "would load \"{name}\"{}",
                        leaving_clause(previous.as_deref(), name)
                    ),
                    format!("-- {}", notice.map(|n| n.message).unwrap_or_default()),
                ],
                announcement: None,
                assessment: None,
                rescue_ref: None,
                rescue_head: None,
                deleted: vec![],
                written: vec![],
                verified: vec![],
            });
        }
        let moved = load_head(
            publisher,
            now,
            &LoadArgs {
                name,
                expect_tip,
                confirm: yes,
            },
        )?;
        return Ok(LoadOutcome {
            dry_run: false,
            name: name.to_string(),
            previous,
            pinned_tip,
            files_state,
            current: Some(moved.current),
            notices: notice.into_iter().collect(),
            sentence: None,
            lines: vec![],
            announcement: None,
            assessment: None,
            rescue_ref: None,
            rescue_head: None,
            deleted: vec![],
            written: vec![],
            verified: vec![],
        });
    }

    // ---- the files half: consequence measured by the same derivation the
    // dry run prints. Nothing below has touched the tree yet.
    let FilesHalf::Restored(restored_files) = files else {
        unreachable!("checked Restored above")
    };
    let PlannedRestore {
        plan, target_root, ..
    } = &restored_files.planned;

    let authority = open_authority(target_root)?;
    let blobs = checkpoint_cas::BlobReader::new(publisher.paths());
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

    let sentence = load_sentence(name, previous.as_deref(), target_root, &announcement);

    if dry_run {
        let mut lines = vec![format!(
            "would load \"{name}\"{} and restore its files into {}",
            leaving_clause(previous.as_deref(), name),
            target_root.display()
        )];
        lines.extend(render_announcement(&announcement, &assessment));
        return Ok(LoadOutcome {
            dry_run: true,
            name: name.to_string(),
            previous,
            pinned_tip,
            files_state: "restored",
            current: None,
            notices: vec![],
            sentence: Some(sentence),
            lines,
            announcement: Some(announcement),
            assessment: Some(assessment),
            rescue_ref: None,
            rescue_head: None,
            deleted: vec![],
            written: vec![],
            verified: vec![],
        });
    }

    if !yes {
        // ONE refusal code on both paths of this verb: a verb must not
        // have two vocabularies for "you have not said yes yet".
        let previous = previous.clone();
        return Err(refuse(
            "ceremony/confirmation-required",
            sentence.clone(),
            ceremony_detail(
                "load",
                &sentence,
                name,
                previous.as_deref(),
                target_root,
                &announcement,
                &assessment,
                Some(&captured),
            )?,
        ));
    }

    // ---- RESCUE FIRST, THEN THE TREE, THEN THE POINTER. The rescue is
    // minted off the head the user is standing on RIGHT NOW, which is why
    // it happens before the pointer moves rather than after.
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
        ignore: Some(restored_files.ignore.clone()),
    };
    let real_args = ExecuteArgs {
        control_dir: store_root.join("restore"),
        resume: false,
        dry_run: false,
    };
    let executed = execute_restore(
        &authority,
        plan,
        &real_args,
        Some(&token),
        Some(&rescue),
        Some(&blobs),
        Some(&captured),
        thresholds,
    )?;

    // THE ORDER-LAW WINDOW (declared Rust advantage): files are at the
    // save point and `current` is unmoved. A kill here recovers by simply
    // re-running load — the files half verifies everything, writes
    // nothing, and the pointer completes.
    checkpoint_store::seam::crash_point("load:files-restored-current-unmoved");

    let moved = load_head(
        publisher,
        now,
        &LoadArgs {
            name,
            expect_tip: Some(&pinned_tip),
            confirm: true,
        },
    )?;

    Ok(LoadOutcome {
        dry_run: false,
        name: name.to_string(),
        previous,
        pinned_tip,
        files_state: "restored",
        current: Some(moved.current),
        notices: vec![],
        sentence: Some(sentence),
        lines: vec![format!(
            "rescued the pre-load tree as checkpoint {} BEFORE writing anything",
            executed.rescue_ref.clone().unwrap_or_default()
        )],
        announcement: Some(announcement),
        assessment: Some(assessment),
        rescue_ref: executed.rescue_ref,
        rescue_head: executed.rescue_head,
        deleted: executed.deleted,
        written: executed.written,
        verified: executed.verified,
    })
}

/// Read the files half of the checkpoint a head names, without touching a
/// thing. A pruned tip is answered as cannot-tell rather than "no files
/// lane": the record's bytes are what would say which lanes it carried.
#[allow(clippy::too_many_arguments)]
fn prepare_files(
    publisher: &Publisher,
    head_name: &str,
    record_id: &RecordId,
    root: Option<&Path>,
    authority: Option<&LiveTreeAuthority>,
    accept_different_root: bool,
) -> Result<FilesHalf, checkpoint_format::CheckpointError> {
    let records = records_reader(publisher);
    let tip = records.read_if_present(record_id).map_err(flatten)?;
    if tip.state != EntryState::Present {
        let short: String = record_id.as_str().chars().take(8).collect();
        return Ok(FilesHalf::CannotTell {
            notice: Notice {
                level: "loud",
                code: "load/files-cannot-tell",
                message: format!(
                    "the record for {short} has been collected, so whether this \
                     save file held any files is UNKNOWABLE — your working tree \
                     was NOT touched"
                ),
            },
        });
    }
    let record = match tip.record {
        Some(r) => r,
        None => {
            return Err(refuse(
                "load/files-cannot-tell",
                "present tip carried no readable record",
                JsonObject::new(),
            ))
        }
    };

    let blobs = checkpoint_cas::BlobReader::new(publisher.paths());
    let registry = publisher_registry();
    let payload = match read_manifest(&blobs, &registry, &record, FILES_LANE).map_err(flatten) {
        Ok(p) => p,
        Err(e) => {
            if e.code == "lane/absent" {
                return Ok(FilesHalf::Absent {
                    notice: Notice {
                        level: "notice",
                        code: "load/files-absent",
                        message: format!(
                            "save file \"{head_name}\" carries no files lane, so \
                             there is nothing to put back — your working tree was \
                             not touched"
                        ),
                    },
                });
            }
            return Err(e);
        }
    };

    // THE TARGET ROOT IS NOT INFERRED HERE. A caller that means "here"
    // says so; what makes the caller's choice safe is the ROOT IDENTITY
    // the manifest carries.
    let root_path = match root {
        Some(r) => r.to_path_buf(),
        None => {
            return Err(refuse(
                "load/no-root",
                "loading a save file that carries files needs the root to restore into; it is never inferred here",
                JsonObject::from([("head", JsonValue::from(head_name))]),
            ))
        }
    };
    let root_resolved = checkpoint_capture::walk::lexical_resolve(&root_path);
    let store_root_real = publisher.paths().root.clone();

    // Floors come from the checkpoint itself, never from a flag; a state
    // lane read failure declares no floors (fails safe-by-design handler).
    let floor_paths = match read_manifest(&blobs, &registry, &record, STATE_LANE) {
        Ok(state_payload) => floors_inside_root(&root_resolved, &state_lane_floors(&state_payload)),
        Err(_) => Vec::new(),
    };

    // The caller acquired the authority BEFORE this function ran; observe
    // through ITS handle so plan and execution share one witness.
    let authority = match authority {
        Some(a) => a,
        None => {
            return Err(refuse(
                "load/no-root",
                "loading a save file that carries files needs an acquired live-tree authority",
                JsonObject::new(),
            ))
        }
    };
    let mut planned = build_restore_plan(
        publisher,
        &payload,
        &root_resolved,
        authority,
        Some(&store_root_real),
        floor_paths,
        None,
        accept_different_root,
    )?;
    planned.plan.source_tip = Some(witness_source(&store_root_real, head_name)?);

    // The rescue uses the SOURCE capture's ignore set: paths the capture
    // ignored were never in the manifest, so they are not at risk from
    // restoring it.
    let ignore = payload_ignore_set(&payload)?;

    Ok(FilesHalf::Restored(Box::new(RestoredFiles {
        planned,
        ignore,
    })))
}

/// Rebuild the typed ignore set from the lane payload's `{source,
/// patterns}` shape (the codec refuses payloads without an ignore set, so
/// this cannot silently become "no ignore").
fn payload_ignore_set(
    payload: &JsonValue,
) -> Result<IgnoreSet, checkpoint_format::CheckpointError> {
    let obj = match payload.as_object() {
        Some(o) => o,
        _ => {
            return Err(refuse(
                "load/bad-payload",
                "files lane payload is not an object",
                JsonObject::new(),
            ))
        }
    };
    let ignore = match obj.get("ignore") {
        Some(JsonValue::Object(i)) => i,
        _ => {
            return Err(refuse(
                "load/no-ignore-set",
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
                "load/no-ignore-set",
                "ignore set carries no patterns array",
                JsonObject::new(),
            ))
        }
    };
    Ok(IgnoreSet { source, patterns })
}

fn state_lane_floors(state_payload: &JsonValue) -> Vec<JsonValue> {
    match state_payload {
        JsonValue::Object(obj) => match obj.get("floors") {
            Some(JsonValue::Array(rows)) => rows
                .iter()
                .filter(|row| {
                    matches!(row,
                        JsonValue::Object(o)
                            if matches!(o.get("path"), Some(JsonValue::Str(p)) if !p.is_empty()))
                })
                .cloned()
                .collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn publisher_registry() -> checkpoint_history::lanes::LaneRegistryReader {
    checkpoint_history::lanes::LaneRegistryReader::engine_lanes()
}

/// One sentence carrying BOTH halves of what `load` does (byte-exact port
/// of load-verb.mjs:277-289). A ceremony that states the cheap half of a
/// destructive act and omits the expensive one is every ceremony defect
/// this engine's hazard register has taken.
pub fn load_sentence(
    name: &str,
    previous: Option<&str>,
    root: &Path,
    announcement: &Announcement,
) -> String {
    let leaving = leaving_clause(previous, name);
    let deletes = announcement.count();
    let writes = (announcement.creates.len() + announcement.relinks.len()) as u64;
    let overwrites = announcement.overwrite_count();
    let overwrite_bytes = announcement.overwrite_bytes();
    let overwrite_clause = if overwrites > 0 {
        format!(" ({overwrites} of them OVERWRITING {overwrite_bytes} bytes of changed content)")
    } else {
        String::new()
    };
    format!(
        "Loading save file \"{name}\"{leaving}. This RESTORES YOUR FILES to that \
         save point in {}: {deletes} file(s) will be DELETED ({} bytes) and \
         {writes} written{overwrite_clause}. The tree you have right now is \
         rescued onto its own head BEFORE anything is deleted.",
        root.display(),
        announcement.total_bytes()
    )
}

fn leaving_clause(previous: Option<&str>, name: &str) -> String {
    match previous {
        Some(prev) if prev != name => {
            format!(" (you are leaving \"{prev}\", which keeps its own line)")
        }
        _ => String::new(),
    }
}

/// The FULL machine contract (load-verb.mjs:168-183): the refusal detail
/// carries the sentence, both identity fields, and the complete measured
/// announcement + assessment — never a reduced summary of itself.
#[allow(clippy::too_many_arguments)]
fn ceremony_detail(
    verb: &str,
    sentence: &str,
    head_name: &str,
    previous: Option<&str>,
    root: &Path,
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
                ("head", str(head_name)),
                (
                    "from",
                    match previous {
                        Some(p) => str(p),
                        None => JsonValue::Null,
                    },
                ),
                ("destructive", JsonValue::Bool(true)),
                ("root", str(&root.display().to_string())),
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
                "run `checkpoint load {head_name} --dry-run` first — it prints the whole plan and touches nothing"
            )),
        ),
    ]))
}
