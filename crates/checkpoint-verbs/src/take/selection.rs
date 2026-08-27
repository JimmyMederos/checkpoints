use std::path::{Path, PathBuf};

use checkpoint_capture::ignore::IgnoreSet;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_history::lanes::read_manifest;
use checkpoint_history::records::RecordStoreReader;
use checkpoint_restore::LiveTreeAuthority;
use checkpoint_store::Publisher;

use crate::plan::{floors_inside_root, in_selection, near_misses};
use crate::rescue_core::witness_source;

use super::{flatten, refuse};

pub(super) struct Selection {
    pub(super) per_selector: Vec<(String, usize)>,
    /// The manifest paths being taken (sorted).
    pub(super) taking: Vec<String>,
}

/// Turn what the user typed into manifest-shaped relative paths.
///
/// THREE refusals, each naming a different mistake: outside the root is
/// not a path in this tree at all; inside a protected boundary is one
/// this engine never writes; (in select) a path the checkpoint does not
/// hold.
pub(super) fn normalize_selectors(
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
pub(super) fn select_entries(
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

pub(super) fn open_authority(
    root: &Path,
) -> Result<LiveTreeAuthority, checkpoint_format::CheckpointError> {
    let rooted = checkpoint_fs::PlatformRootedDir::open(root)
        .map_err(|e| refuse("verbs/open-failed", e.to_string(), JsonObject::new()))?;
    LiveTreeAuthority::from_rooted(rooted, root)
        .map_err(|e| refuse("verbs/open-failed", e.to_string(), JsonObject::new()))
}

/// JS store.resolve parity: a HEAD NAME first, then a record id / hex
/// serial prefix.
pub(super) fn resolve_reference(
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
pub(super) fn head_witness(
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

pub(super) fn state_floors(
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

pub(super) fn payload_ignore_set(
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
