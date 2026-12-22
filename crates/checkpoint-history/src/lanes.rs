//! Lane manifests — the read side of the lane registry plus the three pinned
//! lane codecs' `decode`/`blobRefs` (files, env, state).
//!
//! SCOPE: manifest DECODING only, for the reachability walk.
//! No restore planning execution, no capture, no `writeManifest`.
//! `plan_restore` is included as the pure SHAPE (which lanes a restore may
//! apply and why the rest were left out) — it performs no I/O and plans
//! nothing itself beyond the record's lane entries.

use checkpoint_format::records::CheckpointRecord;
use checkpoint_format::{JsonObject, JsonValue};

use crate::error::{refusal, Error};
use crate::files_lane::OpenLane;
use crate::js::js_field;
use crate::text::utf16_cmp;
use checkpoint_cas::BlobReader;

pub const FILES_LANE: &str = "files";
/// The codec a save writes.
pub const FILES_CODEC_VERSION: i64 = 1;
/// The newest codec this version reads (docs/STORE-FORMAT.md §13).
const FILES_CODEC_READ: i64 = 2;
pub const ENV_LANE: &str = "env";
pub const ENV_CODEC_VERSION: i64 = 1;
pub const STATE_LANE: &str = "state";
pub const STATE_CODEC_VERSION: i64 = 1;

/// A lane's declared capabilities (`LaneRegistry` snapshot shape).
#[derive(Debug, Clone, PartialEq)]
pub struct LaneCapabilities {
    pub restorable: bool,
    pub report_only: bool,
    pub scopes: Vec<String>,
}

/// One registered lane: the contract, plus decode/blobRefs behavior.
#[derive(Debug, Clone, PartialEq)]
pub struct Lane {
    pub name: &'static str,
    pub codec_version: i64,
    pub capabilities: LaneCapabilities,
}

impl Lane {
    /// The newest codec of this lane that can be read.
    fn reads(&self) -> i64 {
        match self.name {
            FILES_LANE => FILES_CODEC_READ,
            _ => self.codec_version,
        }
    }
}

/// The engine's lane registry, read side. It registers exactly the
/// three lanes the engine ships; an unknown lane is an unknown graph
/// and every consumer fails closed on it.
pub struct LaneRegistryReader {
    lanes: Vec<Lane>,
}

impl LaneRegistryReader {
    /// The pinned registry: files, env, state (all codec v1), in the order
    /// the store constructs them.
    pub fn engine_lanes() -> Self {
        LaneRegistryReader {
            lanes: vec![
                Lane {
                    name: FILES_LANE,
                    codec_version: FILES_CODEC_VERSION,
                    capabilities: LaneCapabilities {
                        restorable: true,
                        report_only: false,
                        scopes: Vec::new(),
                    },
                },
                Lane {
                    name: ENV_LANE,
                    codec_version: ENV_CODEC_VERSION,
                    capabilities: LaneCapabilities {
                        restorable: true,
                        report_only: false,
                        // The registry
                        // snapshot carries the env authority scopes into
                        // store.json; an empty list here would write a
                        // different config byte shape than every existing
                        // store carries.
                        scopes: vec![
                            "process".into(),
                            "shell".into(),
                            "user".into(),
                            "machine".into(),
                            "toolchain".into(),
                        ],
                    },
                },
                Lane {
                    name: STATE_LANE,
                    codec_version: STATE_CODEC_VERSION,
                    capabilities: LaneCapabilities {
                        restorable: false,
                        report_only: true,
                        scopes: Vec::new(),
                    },
                },
            ],
        }
    }

    pub fn has(&self, name: &str) -> bool {
        self.lanes.iter().any(|lane| lane.name == name)
    }

    pub fn get(&self, name: &str) -> Result<&Lane, Error> {
        self.lanes
            .iter()
            .find(|lane| lane.name == name)
            .ok_or_else(|| {
                refusal(
                    "lane/unknown",
                    format!("this version of ckpt does not know the {name} lane"),
                    JsonObject::from([("lane", JsonValue::from(name))]),
                )
            })
    }

    /// `names()`: the registry's names, default-sorted.
    pub fn names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.lanes.iter().map(|lane| lane.name).collect();
        names.sort_by(|a, b| utf16_cmp(a, b));
        names
    }
}

impl Default for LaneRegistryReader {
    fn default() -> Self {
        Self::engine_lanes()
    }
}

/// A codec version as the format states it: an INTEGER >= 1. The old
/// ECMAScript-style `>` comparison let a missing, null or string version sail past
/// the too-new check as "not greater", so corruption of the one field that
/// says which codec wrote a lane passed unseen. `code` is the refusal to
/// raise (record entry vs manifest spell it differently).
fn integer_codec_version(
    value: Option<&JsonValue>,
    code: &'static str,
    what: &str,
    lane_name: &str,
) -> Result<i64, Error> {
    match value {
        Some(JsonValue::Int(n)) if *n >= 1 => Ok(*n),
        other => Err(refusal(
            code,
            format!("{what} for the {lane_name} lane needs an integer codec_version >= 1"),
            JsonObject::from([
                ("lane", JsonValue::from(lane_name)),
                ("codecVersion", other.cloned().unwrap_or(JsonValue::Null)),
            ]),
        )),
    }
}

/// The record entry's codec_version for `lane_name`, validated (shared by
/// `read_manifest` and `plan_restore` so neither is lenient on its own).
fn record_codec_version(entry: &JsonValue, lane_name: &str) -> Result<i64, Error> {
    integer_codec_version(
        js_field(entry, "codec_version"),
        "lane/bad-record-codec-version",
        "the record entry",
        lane_name,
    )
}

/// Read and decode a lane payload out of a record. A file list stored in
/// parts is joined, so a caller sees one shape whatever codec wrote it.
pub fn read_manifest(
    blobs: &BlobReader,
    registry: &LaneRegistryReader,
    record: &CheckpointRecord,
    lane_name: &str,
) -> Result<JsonValue, Error> {
    open_lane(blobs, registry, record, lane_name)?.join(blobs)
}

/// [`read_manifest`] without the parts of a file list: for a caller that wants
/// the rest of the payload, or reads the lists of many records.
///
/// - record carries no such lane → `lane/absent`;
/// - unknown lane → `lane/unknown`;
/// - `entry.codec_version > lane.codec_version` → `lane/codec-too-new`;
/// - manifest blob read/hash-verify via the CAS reader (its own codes);
/// - malformed manifest JSON → the `json/*` spelling of a raw
///   `SyntaxError`.
pub fn open_lane(
    blobs: &BlobReader,
    registry: &LaneRegistryReader,
    record: &CheckpointRecord,
    lane_name: &str,
) -> Result<OpenLane, Error> {
    #[cfg(test)]
    crate::counted::note(crate::counted::Read::Manifest);
    let entry = record.lanes().and_then(|lanes| lanes.get(lane_name));
    let Some(entry) = entry else {
        return Err(refusal(
            "lane/absent",
            format!(
                "checkpoint {} carries no {lane_name} lane",
                record.id().as_str()
            ),
            JsonObject::from([
                ("id", JsonValue::from(record.id().as_str())),
                ("lane", JsonValue::from(lane_name)),
            ]),
        ));
    };
    let lane = registry.get(lane_name)?;
    let codec_version = record_codec_version(entry, lane_name)?;
    if codec_version > lane.reads() {
        return Err(refusal(
            "lane/codec-too-new",
            format!(
                "{lane_name} lane was written by codec v{codec_version}; this version of ckpt speaks v{}",
                lane.reads()
            ),
            JsonObject::from([
                ("lane", JsonValue::from(lane_name)),
                ("wrote", JsonValue::Int(codec_version)),
                ("speaks", JsonValue::Int(lane.reads())),
            ]),
        ));
    }
    let manifest_hash = js_field(entry, "manifest_hash")
        .cloned()
        .unwrap_or(JsonValue::Null);
    let descriptor = JsonValue::Object(JsonObject::from([
        ("kind", JsonValue::from("whole")),
        ("hash", manifest_hash),
    ]));
    let bytes = blobs.read_all(&descriptor)?;
    let manifest = checkpoint_format::parse_json_bytes(&bytes)?;
    // THE MANIFEST'S OWN CLAIMS must agree with the record that pointed at
    // it. The hash proves the bytes are the ones named; it does not prove
    // they are a manifest of THIS lane at THIS codec (a swapped-in, validly
    // hashed manifest from another lane, or a stripped header, would
    // otherwise decode as if nothing were wrong).
    if manifest.as_object().is_none() {
        return Err(refusal(
            "lane/bad-manifest",
            format!("{lane_name} lane manifest is not an object"),
            JsonObject::from([("lane", JsonValue::from(lane_name))]),
        ));
    }
    match js_field(&manifest, "lane") {
        Some(JsonValue::Str(name)) if name == lane_name => {}
        other => {
            return Err(refusal(
                "lane/manifest-lane-mismatch",
                format!("the manifest behind the {lane_name} lane entry names another lane"),
                JsonObject::from([
                    ("lane", JsonValue::from(lane_name)),
                    ("manifestLane", other.cloned().unwrap_or(JsonValue::Null)),
                ]),
            ))
        }
    }
    let manifest_codec = integer_codec_version(
        js_field(&manifest, "codec_version"),
        "lane/bad-manifest-codec-version",
        "the manifest",
        lane_name,
    )?;
    if manifest_codec != codec_version {
        return Err(refusal(
            "lane/manifest-codec-mismatch",
            format!(
                "the {lane_name} lane entry says codec v{codec_version} but its manifest says v{manifest_codec}"
            ),
            JsonObject::from([
                ("lane", JsonValue::from(lane_name)),
                ("record", JsonValue::Int(codec_version)),
                ("manifest", JsonValue::Int(manifest_codec)),
            ]),
        ));
    }
    let payload = js_field(&manifest, "payload").cloned();
    if lane.name == FILES_LANE && codec_version >= 2 {
        let (payload, list) = OpenLane::split(payload)?;
        return Ok(OpenLane {
            payload: decode_files_payload(Some(payload))?,
            list: Some(list),
        });
    }
    Ok(OpenLane {
        payload: decode_lane_payload(lane.name, payload)?,
        list: None,
    })
}

/// `read_manifest` where ONLY an absent lane is an answer: `Ok(None)` for
/// `lane/absent`, every other failure (corrupt manifest, hash mismatch,
/// codec cross-check, I/O) propagates. Callers that derive PROTECTIONS from
/// a lane (state floors) must use this, never `Err(_) => default`: a lane
/// that exists but cannot be read is not a lane that declares nothing.
pub fn read_manifest_if_present(
    blobs: &BlobReader,
    registry: &LaneRegistryReader,
    record: &CheckpointRecord,
    lane_name: &str,
) -> Result<Option<JsonValue>, Error> {
    match read_manifest(blobs, registry, record, lane_name) {
        Ok(payload) => Ok(Some(payload)),
        Err(Error::Checkpoint(e)) if e.code == "lane/absent" => Ok(None),
        Err(other) => Err(other),
    }
}

/// The lane codec's `decode`, dispatched by lane name.
pub fn decode_lane_payload(
    lane_name: &str,
    payload: Option<JsonValue>,
) -> Result<JsonValue, Error> {
    match lane_name {
        FILES_LANE => decode_files_payload(payload),
        ENV_LANE => decode_env_payload(payload),
        STATE_LANE => decode_state_payload(payload),
        other => Err(refusal(
            "lane/unknown",
            format!("this version of ckpt does not know the {other} lane"),
            JsonObject::from([("lane", JsonValue::from(other))]),
        )),
    }
}

/// files-lane `decode`: the payload is validated, never rewritten — a
/// manifest whose authority cannot be stated refuses, never silently widens.
fn decode_files_payload(payload: Option<JsonValue>) -> Result<JsonValue, Error> {
    let entries_ok = payload
        .as_ref()
        .and_then(|p| js_field(p, "entries"))
        .is_some_and(|e| e.as_array().is_some());
    if !entries_ok {
        return Err(refusal(
            "files/bad-manifest",
            "files lane manifest is not a files payload",
            JsonObject::new(),
        ));
    }
    let ignore_ok = payload
        .as_ref()
        .and_then(|p| js_field(p, "ignore"))
        .and_then(|i| js_field(i, "patterns"))
        .is_some_and(|p| p.as_array().is_some());
    if !ignore_ok {
        return Err(refusal(
            "files/no-ignore-set",
            "files lane manifest carries no capture-time ignore set; restoring it could delete files the checkpoint never had an opinion about",
            JsonObject::new(),
        ));
    }
    // REFUSE, never silently widen: a manifest carrying a corrupt scope is a
    // manifest whose authority nobody can state. Validated, not rewritten.
    if let Some(scope) = payload.as_ref().and_then(|p| js_field(p, "scope")) {
        normalize_scope_selectors(Some(scope.clone()))?;
    }
    Ok(payload.expect("checked above"))
}

/// env-lane `decode`. Older versions of ckpt sealed environment values INTO
/// this manifest; this one never opens them, but it still checks the manifest's
/// shape, so that `verify` does not call one it cannot follow intact. It
/// references no blob beyond the manifest blob the walk already marks.
fn decode_env_payload(payload: Option<JsonValue>) -> Result<JsonValue, Error> {
    let Some(payload_value) = payload.as_ref() else {
        return Err(refusal(
            "env/bad-manifest",
            "env lane manifest is not an env payload",
            JsonObject::from([("payload", JsonValue::Null)]),
        ));
    };
    let Some(providers) = js_field(payload_value, "providers").and_then(JsonValue::as_array) else {
        return Err(refusal(
            "env/bad-manifest",
            "env lane manifest is not an env payload",
            JsonObject::from([("payload", payload_value.clone())]),
        ));
    };
    const SCOPES: &[&str] = &["process", "shell", "user", "machine", "toolchain"];
    for row in providers {
        let provider = js_field(row, "provider").and_then(JsonValue::as_str);
        let scope = js_field(row, "scope").and_then(JsonValue::as_str);
        let entries = js_field(row, "entries").and_then(JsonValue::as_array);
        if provider.is_none_or(str::is_empty) || scope.is_none() || entries.is_none() {
            return Err(refusal(
                "env/bad-manifest",
                "env provider rows need provider, scope, and entries",
                JsonObject::from([("provider", row.clone())]),
            ));
        }
        let scope = scope.expect("checked");
        if !SCOPES.contains(&scope) {
            return Err(refusal(
                "env/bad-scope",
                format!("unknown env scope: {scope}"),
                JsonObject::from([("scope", JsonValue::from(scope))]),
            ));
        }
        for entry in entries.expect("checked") {
            let valid = js_field(entry, "name")
                .and_then(JsonValue::as_str)
                .is_some_and(|name| !name.is_empty())
                && js_field(entry, "envelope").is_some_and(|value| value.as_object().is_some());
            if !valid {
                return Err(refusal(
                    "env/bad-manifest",
                    "env entries need a non-empty name and envelope object",
                    JsonObject::from([("entry", entry.clone())]),
                ));
            }
        }
    }
    Ok(payload.expect("checked above"))
}

/// state-lane `decode`. Every floor names the path it protects from a restore;
/// a row without one is refused, because skipping it would drop a protection.
fn decode_state_payload(payload: Option<JsonValue>) -> Result<JsonValue, Error> {
    let Some(floors) = payload
        .as_ref()
        .and_then(|p| js_field(p, "floors"))
        .and_then(JsonValue::as_array)
    else {
        return Err(refusal(
            "state/bad-manifest",
            "state lane manifest is not a floor-cursor payload",
            JsonObject::from([("payload", payload.clone().unwrap_or(JsonValue::Null))]),
        ));
    };
    for floor in floors {
        if js_field(floor, "path")
            .and_then(JsonValue::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(refusal(
                "state/bad-manifest",
                "a state floor needs a non-empty path",
                JsonObject::from([("floor", floor.clone())]),
            ));
        }
    }
    Ok(payload.expect("checked above"))
}

/// The lane codec's `blobRefs`: every content object the lane put in the
/// store, read FROM THE MANIFEST ENTRY, never by resolving a hash.
///
/// Returns `Ok(None)` for `null` — the lane saying it could
/// not tell from what it was given (the walk turns that into cannot-tell).
/// env and state DECLARE empty: they store no content objects at all, and a
/// declared-empty is a different fact from an absent declaration.
pub fn lane_blob_refs(lane_name: &str, payload: &JsonValue) -> Result<Option<Vec<String>>, Error> {
    match lane_name {
        FILES_LANE => {
            let Some(entries) = js_field(payload, "entries").and_then(JsonValue::as_array) else {
                return Ok(None); // MUTANT:files-blobrefs-guesses-on-unreadable
            };
            let mut hashes = Vec::new();
            for entry in entries {
                match js_field(entry, "kind").and_then(JsonValue::as_str) {
                    Some("file") => {
                        let Some(hash) = js_field(entry, "hash")
                            .and_then(JsonValue::as_str)
                            .filter(|hash| !hash.is_empty())
                        else {
                            return Ok(None);
                        };
                        hashes.push(hash.to_string());
                    }
                    // Links carry their target directly in the manifest.
                    Some("link") => {}
                    _ => return Ok(None),
                }
            }
            Ok(Some(hashes))
        }
        // EXPLICITLY EMPTY — declared, never omitted.
        ENV_LANE | STATE_LANE => Ok(Some(Vec::new())), // MUTANT:env-blobrefs-claims-unknown / state-blobrefs-claims-unknown
        other => Err(refusal(
            "lane/unknown",
            format!("this version of ckpt does not know the {other} lane"),
            JsonObject::from([("lane", JsonValue::from(other))]),
        )),
    }
}

/// `normalizeScopeSelectors` — the selector list a capture/plan is scoped
/// by. REFUSES rather than narrowing to nothing. Used for decode-side
/// validation (the result is discarded there).
pub fn normalize_scope_selectors(scope: Option<JsonValue>) -> Result<Option<Vec<String>>, Error> {
    let Some(scope) = scope else {
        return Ok(None);
    };
    if scope.is_null() {
        return Ok(None);
    }
    let raw: Option<&[JsonValue]> = match &scope {
        JsonValue::Array(entries) => Some(entries.as_slice()),
        other => js_field(other, "selectors").and_then(JsonValue::as_array),
    };
    let Some(raw) = raw else {
        return Err(refusal(
            "files/bad-scope",
            "a capture scope must be a list of paths",
            JsonObject::from([("scope", scope.clone())]),
        ));
    };
    if raw.is_empty() {
        return Err(refusal(
            "files/empty-scope",
            "a capture scope with no paths would capture nothing; omit the scope to capture the whole root",
            JsonObject::new(),
        ));
    }
    let mut selectors = Vec::new();
    for value in raw {
        let Some(text) = value.as_str() else {
            return Err(refusal(
                "files/bad-scope",
                "every path in a capture scope must be a string",
                JsonObject::from([("value", value.clone())]),
            ));
        };
        // The one POSIX spelling: trim, `\`→`/`, strip a leading `./`,
        // strip trailing slashes.
        let mut normalized = text.trim().replace('\\', "/");
        if let Some(stripped) = normalized.strip_prefix("./") {
            normalized = stripped.to_string();
        }
        while normalized.ends_with('/') {
            normalized.pop();
        }
        if normalized.is_empty() && !text.trim().is_empty() {
            return Err(refusal(
                "files/bad-scope",
                "a capture scope path must name something",
                JsonObject::from([("value", value.clone())]),
            ));
        }
        if normalized.starts_with('/') || has_dotdot_segment(&normalized) {
            return Err(refusal(
                "files/scope-escapes-root",
                "a capture scope path must be relative and must not climb out of the root",
                JsonObject::from([("value", value.clone())]),
            ));
        }
        selectors.push(normalized);
    }
    Ok(Some(selectors))
}

/// ECMAScript `/(^|\/)\.\.(\/|$)/u` — a `..` path segment anywhere.
fn has_dotdot_segment(path: &str) -> bool {
    path.split('/').any(|segment| segment == "..")
}

/// Which lanes a restore may actually apply, and why the rest were left out
/// (SHAPE ONLY: pure over the record, no I/O, no execution).
/// Iterates lane entries in the order `Object.entries(lanes).sort()` gives —
/// default pair-string sort, which for unique keys degenerates to a UTF-16
/// code-unit key sort.
pub fn plan_restore(
    record: &CheckpointRecord,
    registry: &LaneRegistryReader,
) -> Result<PlanRestore, Error> {
    let mut apply = Vec::new();
    let mut excluded = Vec::new();
    let mut notices = Vec::new();

    let mut entries: Vec<(&str, &JsonValue)> = record
        .lanes()
        .map(|lanes| lanes.iter().collect())
        .unwrap_or_default();
    entries.sort_by(|(a, _), (b, _)| utf16_cmp(a, b));

    for (name, entry) in entries {
        if !registry.has(name) {
            excluded.push(PlanExcluded {
                lane: name.to_string(),
                reason: ExclusionReason::UnknownLane,
                entry: entry.clone(),
            });
            notices.push(PlanNotice {
                level: NoticeLevel::Loud,
                code: "lane/unknown-preserved",
                lane: name.to_string(),
                message: format!(
                    "checkpoint {} carries an unknown lane \"{name}\" (codec v{}). It is preserved untouched and excluded from restore.",
                    record.id().as_str(),
                    crate::js::js_string(
                        js_field(entry, "codec_version").unwrap_or(&JsonValue::Null)
                    ),
                ),
            });
            continue;
        }
        let lane = registry.get(name)?;
        let codec_version = record_codec_version(entry, name)?;
        if codec_version > lane.reads() {
            excluded.push(PlanExcluded {
                lane: name.to_string(),
                reason: ExclusionReason::CodecTooNew,
                entry: entry.clone(),
            });
            notices.push(PlanNotice {
                level: NoticeLevel::Loud,
                code: "lane/codec-too-new",
                lane: name.to_string(),
                message: format!(
                    "lane \"{name}\" was written by codec v{}; this version of ckpt speaks v{}. Preserved untouched and excluded from restore.",
                    codec_version,
                    lane.reads(),
                ),
            });
            continue;
        }
        if !lane.capabilities.restorable || lane.capabilities.report_only {
            // MUTANT:report-only-lane-selected
            excluded.push(PlanExcluded {
                lane: name.to_string(),
                reason: if lane.capabilities.report_only {
                    ExclusionReason::ReportOnly
                } else {
                    ExclusionReason::NotRestorable
                },
                entry: entry.clone(),
            });
            notices.push(PlanNotice {
                level: NoticeLevel::Notice,
                code: "lane/report-only",
                lane: name.to_string(),
                message: format!(
                    "lane \"{name}\" is report-only in this version; it is shown, never written."
                ),
            });
            continue;
        }
        if name == ENV_LANE {
            excluded.push(PlanExcluded {
                lane: name.to_string(),
                reason: ExclusionReason::NotRestorable,
                entry: entry.clone(),
            });
            notices.push(PlanNotice {
                level: NoticeLevel::Notice,
                code: "lane/not-restorable",
                lane: name.to_string(),
                message: "this checkpoint holds sealed environment values (lane \"env\"), which this version of ckpt does not read; they are kept, never restored.".to_string(),
            });
            continue;
        }
        apply.push(PlanApply {
            lane: name.to_string(),
            entry: entry.clone(),
        });
    }

    Ok(PlanRestore {
        apply,
        excluded,
        notices,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanApply {
    pub lane: String,
    pub entry: JsonValue,
}

/// Why a lane was excluded from a restore plan. Not serialized (there is
/// no `to_json` on [`PlanRestore`]); `as_str` is for callers and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExclusionReason {
    /// The store names a lane this engine does not know.
    UnknownLane,
    /// The lane entry was written by a newer codec than this engine speaks.
    CodecTooNew,
    /// The lane is report-only in this version.
    ReportOnly,
    /// The lane cannot be restored at all.
    NotRestorable,
}

impl ExclusionReason {
    /// The pinned string (`unknown-lane` / `codec-too-new` / `report-only` /
    /// `not-restorable`).
    pub fn as_str(self) -> &'static str {
        match self {
            ExclusionReason::UnknownLane => "unknown-lane",
            ExclusionReason::CodecTooNew => "codec-too-new",
            ExclusionReason::ReportOnly => "report-only",
            ExclusionReason::NotRestorable => "not-restorable",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanExcluded {
    pub lane: String,
    pub reason: ExclusionReason,
    pub entry: JsonValue,
}

/// How loud a restore-plan notice is (`loud` needs an ack, `notice` is
/// informational).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NoticeLevel {
    /// Must be seen before the plan is applied.
    Loud,
    /// Informational.
    Notice,
}

impl NoticeLevel {
    /// The pinned string (`loud` / `notice`).
    pub fn as_str(self) -> &'static str {
        match self {
            NoticeLevel::Loud => "loud",
            NoticeLevel::Notice => "notice",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanNotice {
    pub level: NoticeLevel,
    pub code: &'static str,
    pub lane: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanRestore {
    pub apply: Vec<PlanApply>,
    pub excluded: Vec<PlanExcluded>,
    pub notices: Vec<PlanNotice>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use checkpoint_format::records::{
        compute_id, compute_integrity, decode_record, CheckpointRecord,
    };

    #[test]
    fn env_decoder_rejects_scope_authority_confusion_and_bad_rows() {
        let payload = |provider: JsonValue| {
            JsonValue::Object(JsonObject::from([
                ("capture_id", JsonValue::from("capture")),
                ("providers", JsonValue::Array(vec![provider])),
            ]))
        };
        let bad_scope = JsonValue::Object(JsonObject::from([
            ("provider", JsonValue::from("process")),
            ("scope", JsonValue::from("evil")),
            ("entries", JsonValue::Array(Vec::new())),
        ]));
        let error = decode_lane_payload(ENV_LANE, Some(payload(bad_scope))).unwrap_err();
        assert_eq!(error.code_string(), "env/bad-scope");

        let bad_entry = JsonValue::Object(JsonObject::from([
            ("provider", JsonValue::from("process")),
            ("scope", JsonValue::from("process")),
            ("entries", JsonValue::Array(vec![JsonValue::Null])),
        ]));
        let error = decode_lane_payload(ENV_LANE, Some(payload(bad_entry))).unwrap_err();
        assert_eq!(error.code_string(), "env/bad-manifest");
    }

    #[test]
    fn env_decoder_preserves_frozen_absent_null_and_empty_capture_id_acceptance() {
        for capture_id in [None, Some(JsonValue::Null), Some(JsonValue::from(""))] {
            let mut payload = JsonObject::from([("providers", JsonValue::Array(Vec::new()))]);
            if let Some(value) = capture_id {
                payload.set("capture_id", value);
            }
            assert!(decode_lane_payload(ENV_LANE, Some(JsonValue::Object(payload))).is_ok());
        }
    }

    #[test]
    fn state_decoder_refuses_a_floor_without_a_path() {
        let decode = |floors: &str| {
            let payload = checkpoint_format::parse_json(&format!(r#"{{"floors":{floors}}}"#));
            decode_lane_payload(STATE_LANE, Some(payload.unwrap()))
        };
        for bad in [
            "[42]",
            "[{}]",
            r#"[{"path":7}]"#,
            r#"[{"path":""}]"#,
            r#"[{"path":"/a"},null]"#,
        ] {
            let error = decode(bad).unwrap_err();
            assert_eq!(error.code_string(), "state/bad-manifest", "{bad}");
        }
        assert!(decode("[]").is_ok());
        assert!(decode(r#"[{"name":"a","path":"/a"}]"#).is_ok());
    }

    fn record_with_lanes(lanes: JsonObject) -> CheckpointRecord {
        let draft = JsonObject::from([
            ("schema_version", JsonValue::from("1.0")),
            ("project_id", JsonValue::from("p")),
            ("root_id", JsonValue::from("r")),
            (
                "producer",
                JsonValue::Object(JsonObject::from([
                    ("app", JsonValue::from("t")),
                    ("version", JsonValue::from("1")),
                ])),
            ),
            ("ts", JsonValue::from("2026-08-19T00:00:00.000Z")),
            ("parents", JsonValue::Array(vec![])),
            ("timeline_id", JsonValue::from("default")),
            ("lanes", JsonValue::Object(lanes)),
        ]);
        let id = compute_id(&draft).unwrap().to_string();
        let mut record = draft;
        record.set("id", JsonValue::from(id.as_str()));
        record.set("short_serial", JsonValue::from(&id[..8]));
        let integrity = compute_integrity(&record).unwrap().to_string();
        record.set("integrity", JsonValue::from(integrity.as_str()));
        decode_record(&checkpoint_format::canonicalize(&JsonValue::Object(record)).unwrap())
            .unwrap()
    }

    fn lane_entry(codec_version: i64) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("codec_version", JsonValue::Int(codec_version)),
            ("manifest_hash", JsonValue::from("ab".repeat(32))),
        ]))
    }

    #[test]
    fn scope_selectors_normalize_the_one_posix_spelling() {
        let scope = JsonValue::Array(vec![
            JsonValue::from(" ./src// "),
            JsonValue::from("docs\\guide\\"),
        ]);
        let got = normalize_scope_selectors(Some(scope)).unwrap().unwrap();
        // trim, backslash → slash, leading ./ stripped, trailing slashes stripped.
        assert_eq!(got[0], "src");
        assert_eq!(got[1], "docs/guide");
        // A null/absent scope selects everything (no list).
        assert_eq!(normalize_scope_selectors(None).unwrap(), None);
        assert_eq!(
            normalize_scope_selectors(Some(JsonValue::Null)).unwrap(),
            None
        );
        // An empty list would capture nothing — refused, never widened.
        let err = normalize_scope_selectors(Some(JsonValue::Array(vec![]))).unwrap_err();
        assert_eq!(err.code_string(), "files/empty-scope");
        let err = normalize_scope_selectors(Some(JsonValue::from("src"))).unwrap_err();
        assert_eq!(err.code_string(), "files/bad-scope");
    }

    #[test]
    fn plan_restore_applies_the_files_lane_alone() {
        let registry = LaneRegistryReader::engine_lanes();
        let record = record_with_lanes(JsonObject::from([
            ("files", lane_entry(1)),
            ("env", lane_entry(1)),
            ("state", lane_entry(1)),
        ]));
        let plan = plan_restore(&record, &registry).unwrap();
        let applied: Vec<&str> = plan.apply.iter().map(|a| a.lane.as_str()).collect();
        assert_eq!(applied, vec!["files"]);
        let state = plan.excluded.iter().find(|e| e.lane == "state").unwrap();
        assert_eq!(state.reason, ExclusionReason::ReportOnly);
        // Sealed values are kept and named, never applied.
        let env = plan.excluded.iter().find(|e| e.lane == "env").unwrap();
        assert_eq!(env.reason, ExclusionReason::NotRestorable);
        assert!(plan.notices.iter().any(|n| n.lane == "env"));
    }

    #[test]
    fn plan_restore_preserves_unknown_and_too_new_lanes_loudly() {
        let registry = LaneRegistryReader::engine_lanes();
        let record = record_with_lanes(JsonObject::from([
            ("files", lane_entry(3)),     // codec too new
            ("holochain", lane_entry(1)), // unknown
        ]));
        let plan = plan_restore(&record, &registry).unwrap();
        assert!(plan.apply.is_empty());
        let files = plan.excluded.iter().find(|e| e.lane == "files").unwrap();
        assert_eq!(files.reason, ExclusionReason::CodecTooNew);
        let unknown = plan
            .excluded
            .iter()
            .find(|e| e.lane == "holochain")
            .unwrap();
        assert_eq!(unknown.reason, ExclusionReason::UnknownLane);
        // Both exclusions are LOUD — silence here is how data gets lost.
        assert!(plan.notices.iter().all(|n| n.level == NoticeLevel::Loud));
        assert_eq!(plan.notices.len(), 2);
    }

    #[test]
    fn blob_refs_come_from_the_manifest_entry() {
        // files: every file entry's hash; link entries declare nothing.
        let payload = JsonValue::Object(JsonObject::from([
            (
                "entries",
                JsonValue::Array(vec![
                    JsonValue::Object(JsonObject::from([
                        ("kind", JsonValue::from("file")),
                        ("hash", JsonValue::from("ab".repeat(32))),
                    ])),
                    JsonValue::Object(JsonObject::from([
                        ("kind", JsonValue::from("link")),
                        ("target", JsonValue::from("/elsewhere")),
                    ])),
                ]),
            ),
            (
                "ignore",
                JsonValue::Object(JsonObject::from([("patterns", JsonValue::Array(vec![]))])),
            ),
        ]));
        let refs = lane_blob_refs(FILES_LANE, &payload).unwrap().unwrap();
        assert_eq!(refs, vec!["ab".repeat(32)]);
        // env and state DECLARE empty — different from null (cannot tell).
        let env_payload =
            JsonValue::Object(JsonObject::from([("providers", JsonValue::Array(vec![]))]));
        assert_eq!(
            lane_blob_refs(ENV_LANE, &env_payload).unwrap(),
            Some(Vec::new())
        );
        let state_payload =
            JsonValue::Object(JsonObject::from([("floors", JsonValue::Array(vec![]))]));
        assert_eq!(
            lane_blob_refs(STATE_LANE, &state_payload).unwrap(),
            Some(Vec::new())
        );
    }

    #[test]
    fn one_malformed_file_entry_makes_the_reference_list_unknown() {
        for entry in [
            r#"{"kind":"file"}"#,
            r#"{"kind":"file","hash":null}"#,
            r#"{"kind":"file","hash":""}"#,
            r#"{"kind":"unknown"}"#,
            r#"{"hash":"maybe-a-file"}"#,
            "null",
        ] {
            let payload = checkpoint_format::parse_json(&format!(
                r#"{{"entries":[{{"kind":"file","hash":"{}"}},{}]}}"#,
                "ab".repeat(32),
                entry
            ))
            .unwrap();
            assert_eq!(
                lane_blob_refs(FILES_LANE, &payload).unwrap(),
                None,
                "{entry}"
            );
        }
    }
}
