//! Describe walkers + the durable restore-intent record (Wave 1 completion).
//!
//! Pure functions over RESOLUTION OUTPUTS: the Wave-2 executor resolves
//! every planned row immediately-before-touch (resolve.rs/write.rs) and
//! these turn those verdicts into the ceremony's measured consequence and
//! the crash-recovery record.

use super::announce::{Announcement, DeleteRow};
use super::resolve::UnlinkResolution;

// EVIDENCE LAW (exit-review finding 3): describe APIs take the AUTHORITY
// plus RELATIVE plan entries and perform their own handle-relative
// observations. Callers cannot hand us pre-measured facts; every size,
// kind, and verdict in an Announcement was observed through the owned
// rooted handle at describe time.

use std::path::{Path, PathBuf};

use super::resolve::resolve_for_unlink;

/// Walk RELATIVE plan paths into a measured announcement. Each path is
/// resolved immediately-before-description through the owned handle;
/// non-ok rows are blocked, never counted.
pub fn describe_delete_set(
    authority: &crate::LiveTreeAuthority,
    root: &str,
    rel_paths: &[String],
    store_root_real: Option<&Path>,
    floor_paths: &[PathBuf],
) -> (Announcement, Vec<(String, String)>) {
    let mut announcement = Announcement {
        root: root.to_string(),
        deletes: vec![],
        overwrites: vec![],
        creates: vec![],
        verified: 0,
        emptied_dirs: vec![],
        kept_dirs: vec![],
    };
    let mut blocked = vec![];
    for path in rel_paths {
        match resolve_for_unlink(authority, path, store_root_real, floor_paths) {
            Ok(UnlinkResolution::Ok { size, is_link, .. }) => {
                announcement.deletes.push(DeleteRow {
                    path: path.clone(),
                    size,
                    is_link,
                })
            }
            Ok(other) => blocked.push((
                path.clone(),
                match other {
                    UnlinkResolution::Gone => "gone".to_string(),
                    UnlinkResolution::Escaped { .. } => "escaped".to_string(),
                    UnlinkResolution::Protected { boundary, .. } => {
                        format!("protected:{boundary}")
                    }
                    UnlinkResolution::Directory { .. } => "directory".to_string(),
                    UnlinkResolution::Ok { .. } => unreachable!(),
                },
            )),
            Err(err) => blocked.push((path.clone(), err.to_string())),
        }
    }
    (announcement, blocked)
}

/// Overwrite facts measured THROUGH THE HANDLE (never ambient fs): an
/// existing parent-validated target contributes bytes_at_risk from its own
/// entry metadata; absent targets are fresh creates with nothing at risk.
pub fn describe_write_set(
    authority: &crate::LiveTreeAuthority,
    rel_paths: &[String],
) -> (Vec<super::announce::OverwriteRow>, Vec<(String, String)>) {
    use super::announce::OverwriteRow;
    let mut overwrites = vec![];
    let mut blocked = vec![];
    for path in rel_paths {
        match authority.rooted().metadata(path) {
            Ok(Some(meta)) => overwrites.push(OverwriteRow {
                path: path.clone(),
                bytes_at_risk: meta.len,
                new_size: 0,
                is_link: meta.kind == checkpoint_fs::backend::EntryKind::Symlink,
            }),
            Ok(None) => {} // fresh create: nothing at risk
            Err(e) => blocked.push((path.clone(), e.to_string())),
        }
    }
    (overwrites, blocked)
}

/// THE DURABLE RESTORE INTENT (`files-restore.mjs:48`) — TYPED (exit-review
/// finding 5): the phase set is exhaustive, `record_type` is fixed by the
/// type system, and arbitrary JSON can no longer be recorded as an intent.
pub const RESTORE_INTENT_FILE: &str = "restore-intent.json";
const RECORD_TYPE: &str = "checkpoint-restore-intent";

/// The exhaustive restore phases (JS: planned/rescued/deleting/writing/
/// complete). Ordering is the crash-recovery story: a phase names what has
/// already HAPPENED, never what is about to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestorePhase {
    Planned,
    Rescued,
    Deleting,
    Writing,
    Complete,
}

impl RestorePhase {
    pub fn as_str(self) -> &'static str {
        match self {
            RestorePhase::Planned => "planned",
            RestorePhase::Rescued => "rescued",
            RestorePhase::Deleting => "deleting",
            RestorePhase::Writing => "writing",
            RestorePhase::Complete => "complete",
        }
    }

    fn from_str(s: &str) -> Option<Self> {
        Some(match s {
            "planned" => RestorePhase::Planned,
            "rescued" => RestorePhase::Rescued,
            "deleting" => RestorePhase::Deleting,
            "writing" => RestorePhase::Writing,
            "complete" => RestorePhase::Complete,
            _ => return None,
        })
    }
}

/// A typed restore-intent record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreIntent {
    pub phase: RestorePhase,
    /// The rescue head ref carried across a resume (JS rescue_ref).
    pub rescue_ref: Option<String>,
    /// The plan digest this intent consents to (stale-plan law anchor).
    pub plan_digest: Option<String>,
}

impl RestoreIntent {
    fn to_json(&self) -> checkpoint_format::JsonValue {
        use checkpoint_format::{JsonObject, JsonValue};
        let mut o = JsonObject::new();
        o.set("record_type", JsonValue::from(RECORD_TYPE));
        o.set("phase", JsonValue::from(self.phase.as_str()));
        o.set(
            "rescue_ref",
            self.rescue_ref
                .as_deref()
                .map(JsonValue::from)
                .unwrap_or(JsonValue::Null),
        );
        o.set(
            "plan_digest",
            self.plan_digest
                .as_deref()
                .map(JsonValue::from)
                .unwrap_or(JsonValue::Null),
        );
        JsonValue::Object(o)
    }

    fn try_from(value: &checkpoint_format::JsonValue) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "intent is not a JSON object".to_string())?;
        match obj
            .get("record_type")
            .and_then(checkpoint_format::JsonValue::as_str)
        {
            Some(RECORD_TYPE) => {}
            other => return Err(format!("record_type is {other:?}, not {RECORD_TYPE:?}")),
        }
        let phase = obj
            .get("phase")
            .and_then(checkpoint_format::JsonValue::as_str)
            .and_then(RestorePhase::from_str)
            .ok_or_else(|| "intent.phase missing or unknown".to_string())?;
        Ok(RestoreIntent {
            phase,
            rescue_ref: obj
                .get("rescue_ref")
                .and_then(checkpoint_format::JsonValue::as_str)
                .map(str::to_string),
            plan_digest: obj
                .get("plan_digest")
                .and_then(checkpoint_format::JsonValue::as_str)
                .map(str::to_string),
        })
    }
}

/// The four inspection answers (exit-review finding 5): absence, a
/// parseable intent, an INCOMPLETE prior run, or UNREADABLE bytes — never
/// collapsed into one error shape a fresh process cannot diagnose.
#[derive(Debug, Clone, PartialEq)]
pub enum RestoreInspection {
    None,
    Readable(RestoreIntent),
    Unreadable { reason: String },
}

/// Record an intent phase durably in the control directory (created
/// recursively; two-space JSON + trailing newline per JS parity).
pub fn record_intent(control_dir: &Path, intent: &RestoreIntent) -> std::io::Result<()> {
    std::fs::create_dir_all(control_dir)?;
    let rooted = checkpoint_fs::PlatformRootedDir::open(control_dir)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let text = format!("{}\n", render_two_space(&intent.to_json(), 0));
    use checkpoint_fs::PublishOptions;
    rooted
        .durable_write(
            RESTORE_INTENT_FILE,
            text.as_bytes(),
            PublishOptions::DURABLE,
        )
        .map(|_| ())
        .map_err(|e| std::io::Error::other(e.to_string()))
}

/// Inspect the control directory's intent state.
pub fn inspect_intent(control_dir: &Path) -> std::io::Result<RestoreInspection> {
    // An absent control directory is a real None (JS parity), not an error.
    if !control_dir.exists() {
        return Ok(RestoreInspection::None);
    }
    let rooted = checkpoint_fs::PlatformRootedDir::open(control_dir)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    match rooted.read_file_bounded(
        RESTORE_INTENT_FILE,
        checkpoint_fs::budget::ByteBudget::RESTORE_INTENT,
    ) {
        Ok(None) => Ok(RestoreInspection::None),
        Ok(Some(bytes)) => {
            let text = String::from_utf8_lossy(&bytes);
            match checkpoint_format::parse_json(&text) {
                Err(e) => Ok(RestoreInspection::Unreadable {
                    reason: format!("malformed JSON: {e}"),
                }),
                Ok(v) => Ok(match RestoreIntent::try_from(&v) {
                    Ok(intent) => RestoreInspection::Readable(intent),
                    Err(reason) => RestoreInspection::Unreadable { reason },
                }),
            }
        }
        Err(e) => Err(std::io::Error::other(e.to_string())),
    }
}

/// Two-space JSON rendering (JS JSON.stringify(value, null, 2) shape).
fn render_two_space(value: &checkpoint_format::JsonValue, indent: usize) -> String {
    use checkpoint_format::JsonValue;
    let pad = "  ".repeat(indent);
    let inner = "  ".repeat(indent + 1);
    match value {
        JsonValue::Object(o) => {
            let rows: Vec<String> = o
                .iter()
                .map(|(k, v)| {
                    let key =
                        checkpoint_format::stringify_json(&JsonValue::from(k.to_string())).unwrap();
                    format!("{inner}{key}: {}", render_two_space(v, indent + 1))
                })
                .collect();
            format!("{{\n{}\n{pad}}}", rows.join(",\n"))
        }
        JsonValue::Array(a) => {
            let rows: Vec<String> = a
                .iter()
                .map(|v| format!("{inner}{}", render_two_space(v, indent + 1)))
                .collect();
            format!("[\n{}\n{pad}]", rows.join(",\n"))
        }
        other => checkpoint_format::stringify_json(other).unwrap_or_else(|_| "null".to_string()),
    }
}

/// EMPTIED-DIRECTORY DERIVATION (files-restore.mjs:567-645): for every
/// parent directory of the doomed set, READ the real directory through the
/// handle and keep those whose remaining children are all doomed (or
/// already-emptied subdirs). Deepest-first ordering for rmdir; dirs keeping
/// children are named with the count. Never guesses from plan scope.
/// Emptied dirs (deepest-first) and kept dirs with remaining-child counts.
pub type EmptiedReport = (Vec<String>, Vec<(String, usize)>);

pub fn derive_emptied_directories(
    authority: &crate::LiveTreeAuthority,
    doomed: &[String],
) -> std::io::Result<EmptiedReport> {
    let rooted = authority.rooted();
    let mut parents: Vec<String> = doomed
        .iter()
        .filter_map(|d| d.rsplit_once('/').map(|(p, _)| p.to_string()))
        .collect();
    parents.sort();
    parents.dedup();
    let mut emptied: Vec<String> = Vec::new();
    let mut kept: Vec<(String, usize)> = Vec::new();
    // Deepest first so nested empties collapse upward.
    parents.sort_by_key(|d| std::cmp::Reverse(d.split('/').count()));
    for dir in &parents {
        let Some(children) = rooted
            .read_dir(dir)
            .map_err(|e| std::io::Error::other(e.to_string()))?
        else {
            continue;
        };
        let remaining: usize = children
            .iter()
            .filter(|c| {
                let child_rel = format!("{dir}/{}", c.name.to_string_lossy());
                !doomed.iter().any(|d| d == &child_rel) && !emptied.iter().any(|e| e == &child_rel)
            })
            .count();
        if remaining == 0 {
            emptied.push(dir.clone());
            // Walk UP: an ancestor whose every child is an emptied subdir
            // empties too; one keeping real children is NAMED with the
            // count (consent must see what survives).
            let mut up = dir.rsplit_once('/').map(|(p, _)| p.to_string());
            while let Some(anc) = up {
                if anc.is_empty() || emptied.iter().any(|e| e == &anc) {
                    break;
                }
                let Some(children) = rooted
                    .read_dir(&anc)
                    .map_err(|e| std::io::Error::other(e.to_string()))?
                else {
                    break;
                };
                let remaining = children
                    .iter()
                    .filter(|c| {
                        let rel = format!("{anc}/{}", c.name.to_string_lossy());
                        !doomed.contains(&rel) && !emptied.contains(&rel)
                    })
                    .count();
                if remaining == 0 {
                    emptied.push(anc.clone());
                    up = anc.rsplit_once('/').map(|(p, _)| p.to_string());
                } else {
                    kept.push((anc, remaining));
                    break;
                }
            }
        } else {
            kept.push((dir.clone(), remaining));
        }
    }
    Ok((emptied, kept))
}
