//! STATE lane capture — floor cursors, and the honesty about how they were
//! taken. Rust port of the frozen `src/state-lane.mjs` (Gate 2 Wave 2; see
//! rust-campaign/GATE2-WAVE2-INTERFACES.md §STATE lane pins).
//!
//! THE FENCE (state-lane.mjs:11–22): this module is a READER and nothing
//! else. There is no writer, no restorer, no executor of any kind — the
//! lane's read-only-ness is the absence of a writer, not a flag on top of
//! one. The exported capability constants carry
//! `{restorable: false, report_only: true}` for the registry story.
//!
//! BARRIER STRENGTH IS DERIVED, NEVER CONSTANT (:70–80): one source AND a
//! transaction token earns `snapshot`; everything else is an `assemblage`
//! carrying its window.
//!
//! Floor observation authority (conductor decision,
//! GATE2-WAVE2-INTERFACES §STATE): operator-declared paths are observed by
//! stat-class metadata FOLLOWING symlinks exactly as the JS `stat` does
//! (:262) for cross-language cursor parity; content is NEVER read.

use std::path::Path;

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

use crate::walk::lexical_resolve;

/// The STATE lane name (`STATE_LANE`, state-lane.mjs:45).
pub const STATE_LANE: &str = "state";
/// Codec version (`STATE_CODEC_VERSION`, :46).
pub const STATE_CODEC_VERSION: i64 = 1;
/// One source read inside one transaction (`BARRIER_SNAPSHOT`, :57).
pub const BARRIER_SNAPSHOT: &str = "snapshot";
/// A window, not a moment (`BARRIER_ASSEMBLAGE`, :58).
pub const BARRIER_ASSEMBLAGE: &str = "assemblage";
/// A floor that was actually read (`FLOOR_READ`, :67).
pub const FLOOR_READ: &str = "read";
/// A floor we merely FAILED to read (`FLOOR_UNREADABLE`, :68).
pub const FLOOR_UNREADABLE: &str = "unreadable";

/// The registered capabilities of the STATE lane (state-lane.mjs:310):
/// the fence that keeps `planRestore` from ever selecting it. Both flags,
/// deliberately — `restorable: false` alone would leave a future refactor
/// one boolean away from arming a lane that renders history over live truth.
pub const STATE_RESTORABLE: bool = false;
pub const STATE_REPORT_ONLY: bool = true;

/// One caller-declared floor: `{name, path}` plus an optional `source`
/// identity used for barrier derivation (:255–258).
#[derive(Debug, Clone)]
pub struct FloorRequest {
    pub name: String,
    pub path: String,
    /// Optional backing-source override; falls back to path, then name.
    pub source: Option<String>,
}

/// A cursor reading function — injectable so a future PG source can supply
/// an LSN from inside a transaction instead of a byte offset (:188–191).
/// Returns `(kind, value)`.
pub type ReadCursor<'a> =
    &'a (dyn Fn(&FloorRequest) -> Result<(String, u64), CheckpointError> + 'a);

fn as_string(value: Option<&JsonValue>) -> Option<&str> {
    value.and_then(JsonValue::as_str)
}

fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|o| o.get(key))
}

/// Parse the raw JSON floors argument into typed requests, applying the JS
/// refusal-first validation order EXACTLY (planFloorCapture :97–177):
///
/// 1. non-array → `state/floors-not-a-list` (the PowerShell hint rides
///    along — a ONE-ELEMENT array rendered as an object is the most likely
///    way an operator authors this wrong);
/// 2. empty array → `state/no-floors`;
/// 3. per entry, in order: missing/empty name → `state/bad-floor`;
///    missing/empty path → `state/bad-floor`; case-insensitive duplicate
///    name → `state/duplicate-floor` (an alias to one file under TWO names
///    is ALLOWED — the guard defends the key space, not the filesystem,
///    :129–149); floor inside the store root → `state/floor-inside-store`.
///
/// The whole list is validated before a single cursor is read: skipping bad
/// entries would mint a checkpoint that says CAPTURED while covering a
/// subset nobody chose.
pub fn plan_floor_capture(
    floors: &JsonValue,
    store_root: Option<&Path>,
) -> Result<Vec<FloorRequest>, CheckpointError> {
    let Some(entries) = floors.as_array() else {
        return Err(refusal(
            "state/floors-not-a-list",
            format!(
                "the floor list must be a JSON ARRAY of {{name, path}}; got {}. \
                 Note that some tools render a one-element array as a bare object — wrap it in [ ].",
                json_type_name(floors)
            ),
            JsonObject::from([("got", JsonValue::from(json_type_name(floors)))]),
        ));
    };
    if entries.is_empty() {
        return Err(refusal(
            "state/no-floors",
            "the state lane was asked to capture zero floors",
            JsonObject::from([("floors", floors.clone())]),
        ));
    }

    let mut seen: Vec<(String, String)> = Vec::new();
    let mut requested = Vec::with_capacity(entries.len());
    for (index, floor) in entries.iter().enumerate() {
        let name = as_string(field(floor, "name")).unwrap_or("");
        if name.is_empty() {
            return Err(refusal(
                "state/bad-floor",
                format!("floor #{index} has no name — refusing the whole list rather than capturing the rest"),
                JsonObject::from([("index", JsonValue::from(index as i64)), ("floor", floor.clone())]),
            ));
        }
        let Some(path) = as_string(field(floor, "path")).filter(|p| !p.is_empty()) else {
            return Err(refusal(
                "state/bad-floor",
                format!("floor \"{name}\" has no path — refusing the whole list rather than capturing the rest"),
                JsonObject::from([("index", JsonValue::from(index as i64)), ("floor", floor.clone())]),
            ));
        };

        // Names collide case-insensitively: the cursor set is keyed by NAME,
        // so "messages" and "Messages" would silently overwrite each other's
        // cursor downstream (:129–139).
        let key = name.to_lowercase();
        if let Some((_, prior)) = seen.iter().find(|(k, _)| *k == key) {
            return Err(refusal(
                "state/duplicate-floor",
                format!("floor \"{name}\" collides with \"{prior}\" — a name-keyed cursor set cannot hold both"),
                JsonObject::from([
                    ("name", JsonValue::from(name)),
                    ("collides_with", JsonValue::from(prior.as_str())),
                ]),
            ));
        }
        seen.push((key, name.to_string()));

        // A floor inside the store invalidates its own reading: the capture
        // writes to the store as it runs, so the cursor is already stale by
        // the time the record carrying it is minted (:159–172).
        if let Some(root) = store_root {
            if is_inside(root, Path::new(path)) {
                return Err(refusal(
                    "state/floor-inside-store",
                    format!("floor \"{name}\" points inside the checkpoint store — its cursor would be invalidated by the capture that records it"),
                    JsonObject::from([
                        ("name", JsonValue::from(name)),
                        ("path", JsonValue::from(path)),
                        ("store_root", JsonValue::from(root.display().to_string())),
                    ]),
                ));
            }
        }

        requested.push(FloorRequest {
            name: name.to_string(),
            path: path.to_string(),
            source: as_string(field(floor, "source")).map(str::to_string),
        });
    }
    Ok(requested)
}

fn json_type_name(value: &JsonValue) -> &'static str {
    match value {
        JsonValue::Null => "null",
        JsonValue::Bool(_) => "boolean",
        JsonValue::Int(_) | JsonValue::ApiNumber(_) => "number",
        JsonValue::Str(_) => "string",
        JsonValue::Array(_) => "array",
        JsonValue::Object(_) => "object",
    }
}

/// Containment computed lexically after resolution, mirroring
/// `isInside` (:179–182) via path.relative semantics: identical root,
/// or a relative remainder that neither escapes nor is absolute.
pub fn is_inside(root: &Path, candidate: &Path) -> bool {
    let root = lexical_resolve(root);
    let candidate = lexical_resolve(candidate);
    candidate.strip_prefix(&root).is_ok()
}

/// The default cursor reader (`defaultReadCursor`, :260–264): a floor's
/// cursor is its byte length — these are append-only floors, so a length IS
/// a position. Stat follows symlinks exactly like the JS, for cross-language
/// cursor-value parity.
fn default_read_cursor(floor: &FloorRequest) -> Result<(String, u64), CheckpointError> {
    if floor.path.is_empty() {
        return Err(refusal(
            "state/bad-floor",
            format!("floor {} has no path and no reader", floor.name),
            JsonObject::from([("floor", floor_json(floor))]),
        ));
    }
    let info = std::fs::metadata(&floor.path).map_err(|e| {
        CheckpointError::io(
            e,
            format!("stat floor {}", floor.name),
            JsonObject::from([("floor", floor_json(floor))]),
        )
    })?;
    Ok(("byte-offset".to_string(), info.len()))
}

fn floor_json(floor: &FloorRequest) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("name", JsonValue::from(floor.name.as_str())),
        ("path", JsonValue::from(floor.path.as_str())),
    ]))
}

/// The JS reads `error.code ?? error.message ?? "unknown"` (:226). Our
/// `CheckpointError::io` puts the Node errno spelling ("ENOENT", "EACCES")
/// in BOTH code and detail["code"], and typed refusals carry their
/// area/subarea codes — so the code itself is the reason.
fn reason_string(error: &CheckpointError) -> String {
    if error.code.is_empty() {
        if error.message.is_empty() {
            "unknown".to_string()
        } else {
            error.message.clone()
        }
    } else {
        error.code.to_string()
    }
}

/// Capture one cursor per declared floor and state, inline, exactly how much
/// coexistence the result is entitled to claim (`captureFloorCursors`,
/// :192–253).
///
/// * `floors`: the RAW JSON argument (shape-validated here, refusal-first);
/// * `store_root`: containment anchor for `state/floor-inside-store`;
/// * `transaction`: presence (with exactly one distinct source) is what
///   earns `snapshot`;
/// * `now`: injected clock — every timestamp comes from it;
/// * `read_cursor`: optional injection over the default byte-offset reader.
pub fn capture_floor_cursors(
    floors: &JsonValue,
    store_root: Option<&Path>,
    transaction: Option<&str>,
    now: &(dyn Fn() -> String + '_),
    read_cursor: Option<ReadCursor>,
) -> Result<JsonValue, CheckpointError> {
    let requested = plan_floor_capture(floors, store_root)?;

    let started_at = now();
    let mut cursors: Vec<JsonValue> = Vec::new();
    for floor in &requested {
        let reader = read_cursor.unwrap_or(&default_read_cursor);
        let path_field = |floor: &FloorRequest| {
            if floor.path.is_empty() {
                JsonValue::Null
            } else {
                JsonValue::from(floor.path.as_str())
            }
        };
        let row = match reader(floor) {
            Ok((kind, value)) => {
                // JS parity (:208): READABLE rows carry `read_at` too — the
                // D-3 conformance divergence proved this port omitted it.
                let read_at = now();
                JsonValue::Object(JsonObject::from([
                    ("name", JsonValue::from(floor.name.as_str())),
                    ("path", path_field(floor)),
                    ("state", JsonValue::from(FLOOR_READ)),
                    (
                        "cursor",
                        JsonValue::Object(JsonObject::from([
                            ("kind", JsonValue::from(kind.as_str())),
                            ("value", JsonValue::from(value as i64)),
                        ])),
                    ),
                    ("read_at", JsonValue::from(read_at)),
                ]))
            }
            Err(error) => {
                // HANDLER (fails-safe-by-design, :209–228): one unreadable
                // floor must not abort the capture, but ABSENT AND UNREADABLE
                // ARE DIFFERENT FACTS — recording cursor 0 here would
                // manufacture a confident claim about a floor we merely
                // failed to read.
                JsonValue::Object(JsonObject::from([
                    ("name", JsonValue::from(floor.name.as_str())),
                    ("path", path_field(floor)),
                    ("state", JsonValue::from(FLOOR_UNREADABLE)),
                    ("cursor", JsonValue::Null),
                    ("reason", JsonValue::from(reason_string(&error))),
                    ("read_at", JsonValue::from(now())),
                ]))
            }
        };
        cursors.push(row);
    }
    let ended_at = now();

    // Distinct backing sources (`sourcesOf`, :255–258): source ?? path ?? name.
    let mut sources: Vec<String> = Vec::new();
    for floor in &requested {
        let id = floor.source.clone().unwrap_or_else(|| {
            if floor.path.is_empty() {
                floor.name.clone()
            } else {
                floor.path.clone()
            }
        });
        if !sources.contains(&id) {
            sources.push(id);
        }
    }
    // deriveBarrier (:77–80): one source AND a transaction token is the only
    // shape that earns snapshot. MUTANT anchor barrier-strength-constant.
    let barrier = if sources.len() == 1 && transaction.is_some() {
        BARRIER_SNAPSHOT
    } else {
        BARRIER_ASSEMBLAGE
    };

    Ok(JsonValue::Object(JsonObject::from([
        ("barrier", JsonValue::from(barrier)),
        (
            "window",
            JsonValue::Object(JsonObject::from([
                ("started_at", JsonValue::from(started_at)),
                ("ended_at", JsonValue::from(ended_at)),
            ])),
        ),
        ("coexistence_claimed", JsonValue::Bool(false)),
        (
            "requested",
            JsonValue::Array(
                requested
                    .iter()
                    .map(|f| {
                        JsonValue::Object(JsonObject::from([
                            ("name", JsonValue::from(f.name.as_str())),
                            ("path", JsonValue::from(f.path.as_str())),
                        ]))
                    })
                    .collect(),
            ),
        ),
        ("floors", JsonValue::Array(cursors)),
    ])))
}
