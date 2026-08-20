//! `verifyStore` — IS MY STORE INTACT? Ported from the frozen
//! `verify-verb.mjs` (tree 9005218a). Three answers, never two, plus
//! `retired` for what the sweep's own receipts account for. See the crate
//! docs for the classified divergences (CL-1 above all).
//!
//! The walk answers five questions, and every failure becomes a VERDICT ROW
//! about the thing that failed — never silence, never a shortened walk:
//!
//! - Q1 every record (the verifying read re-derives both hashes) and what it
//!   claims to reference: ancestry, lane manifests, sealed ENV values;
//! - Q2 every head file, ONE AT A TIME (a bulk read would fold one torn
//!   head into `heads: 0` — the oracle's recorded defect);
//! - Q3 the journal (unreadable means undo/redo lost their history);
//! - Q4 every referenced object, RE-HASHED by streaming the bytes itself —
//!   never through `BlobReader`, whose quarantine side effect would make a
//!   diagnostic unrepeatable;
//! - Q5 orphans: counted, never judged.

use std::collections::BTreeSet;

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::{CheckpointError, ContentHash, RecordId};
use checkpoint_history::error::Error;
use checkpoint_history::lanes::{lane_blob_refs, read_manifest};
use checkpoint_history::store::StoreReader;

use crate::envelope::{open_all, KeyProvider, SealedEntry};
use crate::jsval::field;
use crate::receipts::{
    explain_missing_object, quarantine_copy, why_it_is_gone, StoreFs, GONE_RETIRED, GONE_UNREADABLE,
};

pub const VERIFY_SCHEMA_VERSION: i64 = 1;

/// The bytes on disk hash to the address they are filed under.
pub const VERIFY_INTACT: &str = "intact";
/// They do not — or the object is gone and nothing accounts for it.
pub const VERIFY_DAMAGED: &str = "damaged";
/// The check could not be run: an I/O condition, a missing key, --quick.
pub const VERIFY_CANNOT_TELL: &str = "cannot-tell";
/// Missing, and the sweep's own receipts say the collector took it.
pub const VERIFY_RETIRED: &str = "retired";

/// An I/O condition is not a corruption verdict (INTERFACES.md pinned set).
pub const CANNOT_TELL_CODES: [&str; 10] = [
    "EPERM",
    "EACCES",
    "EBUSY",
    "EMFILE",
    "ENFILE",
    "EAGAIN",
    "EIO",
    "ETIMEDOUT",
    "EISDIR",
    "UNKNOWN",
];

/// How many finding rows the TEXT render prints before it counts the rest.
pub const FINDING_SAMPLE: usize = 12;

const OBJECT_BLOB: &str = "blob";
const OBJECT_RECORD: &str = "record";

/// Objects are hashed with no read cap (the JS streams unbounded); the
/// RootedDir law requires a named budget, so this role's ceiling is "what
/// the store holds".
const OBJECT_BUDGET: checkpoint_fs::ByteBudget = checkpoint_fs::ByteBudget {
    role: "verify-object",
    bytes: u64::MAX,
};

/// Head files: the threat-model's head budget. A head past 64 KiB refuses
/// `fs/budget-exceeded`, which classifies CANNOT-TELL (FS-THREAT-MODEL §8
/// B2/B3): a self-chosen budget breach on read is honesty about OUR limit,
/// never a statement about the bytes — the JS reads and parses that head
/// fine, so calling it damaged would be a false corruption verdict.
const HEAD_BUDGET: checkpoint_fs::ByteBudget = checkpoint_fs::ByteBudget::HEAD;

/// Which verdict a bare errno spelling is: an fs condition we could not see
/// past is cannot-tell; anything else is a statement about the bytes. Typed
/// (`area/code`) errors go through [`classify_checkpoint_error`], which also
/// consults the errno a wrapper carries in `detail.code`.
pub fn classify_error_code(code: &str) -> &'static str {
    if CANNOT_TELL_CODES.contains(&code) {
        VERIFY_CANNOT_TELL
    } else {
        VERIFY_DAMAGED
    }
}

/// The classifier for a typed [`CheckpointError`]. Two folds beyond the
/// errno table (R-7, extended to verify):
///
/// - A wrapper that CARRIES the errno the JS classifier would have seen —
///   `cas/object-unreadable`'s `detail.code` is exactly that spelling — is
///   classified on the carried errno, so an EACCES/EISDIR inside the wrapper
///   is cannot-tell rather than a false damage verdict.
/// - A self-chosen budget or depth refusal (`fs/budget-exceeded`,
///   `cas/object-too-large`, `json/too-deep`) is honesty about our own
///   limit, never corruption, and must not make a store unopenable.
fn classify_checkpoint_error(error: &CheckpointError) -> &'static str {
    if let Some(errno) = error.detail.get("code").and_then(JsonValue::as_str) {
        if CANNOT_TELL_CODES.contains(&errno) {
            return VERIFY_CANNOT_TELL;
        }
    }
    if matches!(
        error.code,
        "fs/budget-exceeded" | "cas/object-too-large" | "json/too-deep"
    ) {
        return VERIFY_CANNOT_TELL;
    }
    classify_error_code(error.code)
}

fn classify_error(error: &Error) -> &'static str {
    match error {
        Error::Checkpoint(error) => classify_checkpoint_error(error),
        Error::Io(_) => classify_error_code(&error.code_string()),
    }
}

/// `reason(error)`: `{code}: {message}`. For raw OS errors the message is
/// Rust's `io::Error` text, not Node's — see the crate's compat notes; the
/// code (which classification reads) is the exact Node errno spelling.
fn reason_checkpoint(error: &CheckpointError) -> String {
    format!("{}: {}", error.code, error.message)
}

fn reason(error: &Error) -> String {
    match error {
        Error::Checkpoint(err) => reason_checkpoint(err),
        Error::Io(err) => format!("{}: {}", checkpoint_format::os_code(err), err),
    }
}

/// The accounting for one missing object: verdict + `gone` + sentence.
struct MissingAccount {
    state: &'static str,
    gone: JsonValue,
    detail: String,
}

/// `accountForMissing(store, kind, id)` — quarantine FIRST (physical
/// evidence about THESE bytes), then the sweep's receipts.
fn account_for_missing(fs: &StoreFs, store: &StoreReader, kind: &str, id: &str) -> MissingAccount {
    if kind == OBJECT_BLOB {
        if let Some(file) = quarantine_copy(fs, &store.paths.root, id) {
            return MissingAccount {
                state: VERIFY_DAMAGED,
                gone: JsonValue::from("quarantined"),
                detail: format!(
                    "a read found these bytes CORRUPT and moved them to {} — this engine's own quarantine, not bytes vanishing. The file is still there if you want to see what it became.",
                    file.display()
                ),
            };
        }
    }
    let gone = explain_missing_object(fs, &store.paths.root, kind, id);
    let detail = why_it_is_gone(&gone);
    if gone.state == GONE_RETIRED {
        return MissingAccount {
            state: VERIFY_RETIRED,
            gone: JsonValue::from(GONE_RETIRED),
            detail,
        };
    }
    // R-6, OWNER-RULED 2026-08-20 (rust-campaign/RULINGS.md §"R-6 resolved
    // on evidence"): receipts that cannot be READ are an I/O condition, not
    // a corruption verdict — cannot-tell. This diverges from the frozen JS
    // deliberately: verify-verb.mjs:212 maps receipts-unreadable to damaged
    // where sweep.mjs:257's own wording says cannot-tell; the tension is
    // JS-internal and the three-state honesty doctrine governs over parity.
    if gone.state == GONE_UNREADABLE {
        return MissingAccount {
            state: VERIFY_CANNOT_TELL,
            gone: JsonValue::from(gone.state),
            detail,
        };
    }
    MissingAccount {
        state: VERIFY_DAMAGED,
        gone: JsonValue::from(gone.state),
        detail,
    }
}

/// The walk's recorder: counts and states always move together; `listed:
/// false` suppresses the ROW (the --quick case), never the arithmetic.
struct Recorder {
    findings: Vec<JsonValue>,
    states: BTreeSet<&'static str>,
    intact: u64,
    damaged: u64,
    cannot_tell: u64,
    retired: u64,
}

impl Recorder {
    fn new() -> Self {
        Recorder {
            findings: Vec::new(),
            states: BTreeSet::new(),
            intact: 0,
            damaged: 0,
            cannot_tell: 0,
            retired: 0,
        }
    }

    fn record(&mut self, state: &'static str, row: JsonObject, listed: bool) {
        match state {
            VERIFY_INTACT => self.intact += 1,
            VERIFY_DAMAGED => self.damaged += 1,
            VERIFY_CANNOT_TELL => self.cannot_tell += 1,
            VERIFY_RETIRED => self.retired += 1,
            _ => unreachable!("the four verdicts"),
        }
        self.states.insert(state);
        if state != VERIFY_INTACT && listed {
            let mut finding = JsonObject::from([("state", JsonValue::from(state))]);
            for (key, value) in row.iter() {
                finding.set(key, value.clone());
            }
            self.findings.push(JsonValue::Object(finding));
        }
    }

    /// `worst(states)`: damaged > cannot-tell > intact; RETIRED IS NOT A
    /// VERDICT ABOUT THE STORE — counted and announced, never degrading.
    fn worst(&self) -> &'static str {
        if self.states.contains(VERIFY_DAMAGED) {
            VERIFY_DAMAGED
        } else if self.states.contains(VERIFY_CANNOT_TELL) {
            VERIFY_CANNOT_TELL
        } else {
            VERIFY_INTACT
        }
    }
}

/// Insertion-ordered `hash -> sites` map (JS `Map`).
#[derive(Default)]
struct Referenced {
    order: Vec<String>,
    map: std::collections::HashMap<String, Vec<JsonObject>>,
}

impl Referenced {
    fn note(&mut self, hash: &str, site: JsonObject) {
        match self.map.get_mut(hash) {
            Some(sites) => sites.push(site),
            None => {
                self.order.push(hash.to_string());
                self.map.insert(hash.to_string(), vec![site]);
            }
        }
    }

    fn contains(&self, name: &str) -> bool {
        self.map.contains_key(name)
    }

    /// `digestOf(keys)`: sorted, newline-joined, sha256 — a constant-cost
    /// fingerprint of the exact object SET.
    fn digest(&self) -> String {
        let mut sorted = self.order.clone();
        sorted.sort();
        checkpoint_format::sha256_hex(sorted.join("\n").as_bytes())
    }
}

/// Entry paths by content address, where the decoded payload carries them
/// (FIRST NAME WINS; the reference count is reported separately).
fn paths_by_hash(payload: &JsonValue) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let entries = match field(payload, "entries").and_then(JsonValue::as_array) {
        Some(entries) => entries,
        None => return map,
    };
    for entry in entries {
        let (Some(hash), Some(path)) = (
            field(entry, "hash").and_then(JsonValue::as_str),
            field(entry, "path").and_then(JsonValue::as_str),
        ) else {
            continue;
        };
        map.entry(hash.to_string())
            .or_insert_with(|| path.to_string());
    }
    map
}

/// A MANIFEST THAT PARSES IS NOT A CHECKPOINT THAT RESTORES: sealed values
/// are OPENED, exactly as a restore opens them. A key we were not given is
/// NOT damage — cannot-tell, because nothing was learned about whether the
/// values survived.
fn verify_sealed(
    record_id: &str,
    lane: &str,
    payload: &JsonValue,
    key_provider: Option<&dyn KeyProvider>,
    recorder: &mut Recorder,
) {
    let providers = field(payload, "providers")
        .and_then(JsonValue::as_array)
        .map(|providers| providers.to_vec())
        .unwrap_or_default();
    let mut sealed: Vec<SealedEntry> = Vec::new();
    for provider in &providers {
        let scope = field(provider, "scope").cloned().unwrap_or(JsonValue::Null);
        let entries = field(provider, "entries")
            .and_then(JsonValue::as_array)
            .map(|entries| entries.to_vec())
            .unwrap_or_default();
        for row in entries {
            sealed.push(SealedEntry {
                name: field(&row, "name").cloned().unwrap_or(JsonValue::Null),
                scope: scope.clone(),
                envelope: field(&row, "envelope").cloned().unwrap_or(JsonValue::Null),
            });
        }
    }
    if sealed.is_empty() {
        return;
    }
    let base = || -> JsonObject {
        JsonObject::from([
            ("q", JsonValue::from("sealed-entries-open")),
            ("kind", JsonValue::from(OBJECT_RECORD)),
            ("id", JsonValue::from(record_id)),
            ("lane", JsonValue::from(lane)),
        ])
    };
    let Some(provider) = key_provider else {
        let mut row = base();
        row.set("sealed", JsonValue::Int(sealed.len() as i64));
        row.set(
            "detail",
            JsonValue::from(format!(
                "{} sealed value(s) were NOT checked: no key was supplied, so this run cannot say whether they survived — pass --key-file or CHECKPOINT_ENV_KEY for a full verdict",
                sealed.len()
            )),
        );
        recorder.record(VERIFY_CANNOT_TELL, row, true);
        return;
    };
    let capture_id = field(payload, "capture_id");
    match open_all(provider, &sealed, capture_id) {
        Ok(opened) => {
            let mut row = base();
            row.set("sealed", JsonValue::Int(opened.len() as i64));
            recorder.record(VERIFY_INTACT, row, true);
        }
        Err(error) => {
            let failures = error
                .detail
                .get("failures")
                .and_then(JsonValue::as_array)
                .map(|rows| rows.to_vec())
                .unwrap_or_default();
            // CL-1 (DOCTRINE-2026-08-20 item 1): the JS checks the DEAD codes
            // env/unknown-key[-version] here while the envelope actually
            // throws env/key-missing — so JS keyless verify reads DAMAGED.
            // Doctrine (three-state honesty) governs: a key this run was not
            // given is cannot-tell. The detail sentence keeps the JS dead
            // branch's own wording.
            let not_my_key = !failures.is_empty()
                && failures.iter().all(|row| {
                    matches!(
                        field(row, "code").and_then(JsonValue::as_str),
                        Some("env/key-missing" | "env/unknown-key" | "env/unknown-key-version")
                    )
                });
            let mut row = base();
            row.set("sealed", JsonValue::Int(sealed.len() as i64));
            row.set(
                "detail",
                JsonValue::from(if not_my_key {
                    format!(
                        "sealed with a key this run was not given ({}), so nothing is being claimed about those values",
                        error.code
                    )
                } else {
                    reason_checkpoint(&error)
                }),
            );
            recorder.record(
                if not_my_key {
                    VERIFY_CANNOT_TELL
                } else {
                    VERIFY_DAMAGED
                },
                row,
                true,
            );
        }
    }
}

/// `countOrphans(objectsDir, referenced)` — objects on disk that nothing
/// references: counted with their bytes, never called damage. Returns
/// (objects, bytes, unreadable sentence or None).
fn count_orphans(
    fs: &StoreFs,
    store: &StoreReader,
    referenced: &Referenced,
) -> (u64, u64, Option<String>) {
    let mut objects = 0u64;
    let mut bytes = 0u64;

    fn walk(
        fs: &StoreFs,
        rel: &str,
        abs: &std::path::Path,
        referenced: &Referenced,
        objects: &mut u64,
        bytes: &mut u64,
    ) -> Option<String> {
        let entries = match fs.read_dir(rel) {
            Ok(Some(entries)) => entries,
            // A store with no objects yet (or one that vanished mid-walk).
            Ok(None) => return None,
            Err(error) => return Some(format!("{} reading {}", error.code, abs.display())),
        };
        for entry in entries {
            let name = entry.name.to_string_lossy().into_owned();
            let child_rel = format!("{rel}/{name}");
            let child_abs = abs.join(&name);
            // COMPAT: JS `entry.isDirectory()`; a symlinked directory is NOT
            // recursed (Dirent.isDirectory is false for links) — and
            // RootedDir would refuse to follow it anyway.
            let is_dir = match entry.kind {
                checkpoint_fs::EntryKind::Dir => true,
                checkpoint_fs::EntryKind::Unknown => matches!(
                    fs.metadata(&child_rel),
                    Ok(Some(meta)) if meta.kind == checkpoint_fs::EntryKind::Dir
                ),
                _ => false,
            };
            if is_dir {
                if let Some(failed) = walk(fs, &child_rel, &child_abs, referenced, objects, bytes) {
                    return Some(failed);
                }
                continue;
            }
            if referenced.contains(&name) {
                continue;
            }
            *objects += 1;
            // COMPAT: JS `stat` follows a symlink; this lstats (a report
            // column, never a verdict input). Failure costs only the size.
            if let Ok(Some(meta)) = fs.metadata(&child_rel) {
                *bytes += meta.len;
            }
        }
        None
    }

    let unreadable = walk(
        fs,
        "objects",
        &store.paths.objects_dir,
        referenced,
        &mut objects,
        &mut bytes,
    );
    (objects, bytes, unreadable)
}

/// `verifyStore({store, registry, keyProvider, readData, now})`.
///
/// The registry is the store's own (`LaneRegistryReader::engine_lanes()`);
/// the JS takes it as a parameter only because the engine object carries
/// it. `now` is a millisecond clock (the conformance corpus pins it, which
/// is why `elapsed_ms` is 0 there).
pub fn verify_store(
    store: &StoreReader,
    key_provider: Option<&dyn KeyProvider>,
    read_data: bool,
    now: impl Fn() -> f64,
) -> Result<JsonValue, Error> {
    let started = now();
    let fs = StoreFs::open(&store.paths.root);
    let mut recorder = Recorder::new();
    let mut referenced = Referenced::default();
    let mut bytes_read: u64 = 0;

    // ===== Q1. EVERY RECORD, AND WHAT IT CLAIMS TO REFERENCE. =====
    let mut ids: Vec<String> = Vec::new();
    match store.records.list_ids() {
        Ok(listed) => ids = listed,
        Err(error) => recorder.record(
            classify_error(&error),
            JsonObject::from([
                ("q", JsonValue::from("records-enumerable")),
                ("kind", JsonValue::from("store")),
                (
                    "id",
                    JsonValue::from(store.paths.records_dir.display().to_string()),
                ),
                ("detail", JsonValue::from(reason(&error))),
            ]),
            true,
        ),
    }

    for id in &ids {
        let record_id = match RecordId::new(id.as_str()) {
            Ok(record_id) => record_id,
            Err(error) => {
                // The JS `read(id)` hits the same id gate (`record/bad-id`).
                recorder.record(
                    classify_checkpoint_error(&error),
                    JsonObject::from([
                        ("q", JsonValue::from("record-verifies")),
                        ("kind", JsonValue::from(OBJECT_RECORD)),
                        ("id", JsonValue::from(id.as_str())),
                        ("detail", JsonValue::from(reason_checkpoint(&error))),
                    ]),
                    true,
                );
                continue;
            }
        };
        let entry = match store.records.read(&record_id) {
            Ok(entry) => entry,
            Err(error) => {
                recorder.record(
                    classify_error(&error),
                    JsonObject::from([
                        ("q", JsonValue::from("record-verifies")),
                        ("kind", JsonValue::from(OBJECT_RECORD)),
                        ("id", JsonValue::from(id.as_str())),
                        ("detail", JsonValue::from(reason(&error))),
                    ]),
                    true,
                );
                continue;
            }
        };
        recorder.record(
            VERIFY_INTACT,
            JsonObject::from([
                ("q", JsonValue::from("record-verifies")),
                ("kind", JsonValue::from(OBJECT_RECORD)),
                ("id", JsonValue::from(id.as_str())),
            ]),
            true,
        );

        // ===== Q1b. DOES THE ANCESTRY STILL EXIST? =====
        let parents: Vec<JsonValue> = entry
            .parents()
            .map(|parents| parents.to_vec())
            .unwrap_or_default();
        for parent in &parents {
            let parent_id = parent.as_str().unwrap_or("");
            if parent_id.is_empty() {
                recorder.record(
                    VERIFY_DAMAGED,
                    JsonObject::from([
                        ("q", JsonValue::from("ancestry-well-formed")),
                        ("kind", JsonValue::from(OBJECT_RECORD)),
                        ("id", JsonValue::from(id.as_str())),
                        (
                            "detail",
                            JsonValue::from(format!(
                                "this record names a parent that is not a checkpoint id: {}",
                                checkpoint_format::stringify_json(parent)
                                    .unwrap_or_else(|_| "?".to_string())
                            )),
                        ),
                    ]),
                    true,
                );
                continue;
            }
            let parent_rid = match RecordId::new(parent_id) {
                Ok(parent_rid) => parent_rid,
                Err(error) => {
                    // `has(parent)` hits the id gate in the JS too.
                    recorder.record(
                        classify_checkpoint_error(&error),
                        JsonObject::from([
                            ("q", JsonValue::from("ancestry-complete")),
                            ("kind", JsonValue::from(OBJECT_RECORD)),
                            ("id", JsonValue::from(parent_id)),
                            ("child", JsonValue::from(id.as_str())),
                            ("detail", JsonValue::from(reason_checkpoint(&error))),
                        ]),
                        true,
                    );
                    continue;
                }
            };
            match store.records.has(&parent_rid) {
                // Present is NOT counted here: that record gets its own
                // verdict from the walk above.
                Ok(true) => continue,
                Err(error) => {
                    recorder.record(
                        classify_error(&error),
                        JsonObject::from([
                            ("q", JsonValue::from("ancestry-complete")),
                            ("kind", JsonValue::from(OBJECT_RECORD)),
                            ("id", JsonValue::from(parent_id)),
                            ("child", JsonValue::from(id.as_str())),
                            ("detail", JsonValue::from(reason(&error))),
                        ]),
                        true,
                    );
                    continue;
                }
                Ok(false) => {}
            }
            let missing = account_for_missing(&fs, store, OBJECT_RECORD, parent_id);
            recorder.record(
                missing.state,
                JsonObject::from([
                    ("q", JsonValue::from("ancestry-complete")),
                    ("kind", JsonValue::from(OBJECT_RECORD)),
                    ("id", JsonValue::from(parent_id)),
                    ("child", JsonValue::from(id.as_str())),
                    ("gone", missing.gone),
                    ("detail", JsonValue::from(missing.detail)),
                ]),
                true,
            );
        }

        // ===== Q1c. LANES: MANIFESTS, CONTENT REFERENCES, SEALED VALUES. =====
        let lanes: Vec<(String, JsonValue)> = entry
            .lanes()
            .map(|lanes| {
                lanes
                    .iter()
                    .map(|(name, value)| (name.to_string(), value.clone()))
                    .collect()
            })
            .unwrap_or_default();
        for (lane, lane_entry) in &lanes {
            let manifest_hash = field(lane_entry, "manifest_hash").and_then(JsonValue::as_str);
            let Some(manifest_hash) = manifest_hash.filter(|hash| !hash.is_empty()) else {
                recorder.record(
                    VERIFY_DAMAGED,
                    JsonObject::from([
                        ("q", JsonValue::from("lane-entry-well-formed")),
                        ("kind", JsonValue::from(OBJECT_RECORD)),
                        ("id", JsonValue::from(id.as_str())),
                        ("lane", JsonValue::from(lane.as_str())),
                        (
                            "detail",
                            JsonValue::from("the lane entry carries no manifest_hash"),
                        ),
                    ]),
                    true,
                );
                continue;
            };
            referenced.note(
                manifest_hash,
                JsonObject::from([
                    ("record", JsonValue::from(id.as_str())),
                    ("lane", JsonValue::from(lane.as_str())),
                    ("role", JsonValue::from("manifest")),
                ]),
            );

            // AN UNKNOWN LANE IS AN UNKNOWN OBJECT GRAPH.
            if !store.registry.has(lane) {
                recorder.record(
                    VERIFY_CANNOT_TELL,
                    JsonObject::from([
                        ("q", JsonValue::from("lane-known")),
                        ("kind", JsonValue::from(OBJECT_RECORD)),
                        ("id", JsonValue::from(id.as_str())),
                        ("lane", JsonValue::from(lane.as_str())),
                        (
                            "detail",
                            JsonValue::from(format!(
                                "this build has no codec for the {lane} lane, so its content objects cannot be enumerated"
                            )),
                        ),
                    ]),
                    true,
                );
                continue;
            }

            let payload = match read_manifest(&store.blobs, &store.registry, &entry, lane) {
                Ok(payload) => payload,
                Err(error) => {
                    recorder.record(
                        classify_error(&error),
                        JsonObject::from([
                            ("q", JsonValue::from("lane-manifest-decodes")),
                            ("kind", JsonValue::from(OBJECT_RECORD)),
                            ("id", JsonValue::from(id.as_str())),
                            ("lane", JsonValue::from(lane.as_str())),
                            ("detail", JsonValue::from(reason(&error))),
                        ]),
                        true,
                    );
                    continue;
                }
            };

            let refs = lane_blob_refs(lane, &payload)?;
            let Some(refs) = refs else {
                recorder.record(
                    VERIFY_CANNOT_TELL,
                    JsonObject::from([
                        ("q", JsonValue::from("lane-enumerates-its-blobs")),
                        ("kind", JsonValue::from(OBJECT_RECORD)),
                        ("id", JsonValue::from(id.as_str())),
                        ("lane", JsonValue::from(lane.as_str())),
                        (
                            "detail",
                            JsonValue::from(
                                "the lane could not enumerate its content objects from this payload",
                            ),
                        ),
                    ]),
                    true,
                );
                continue;
            };
            let named = paths_by_hash(&payload);
            for hash in &refs {
                referenced.note(
                    hash,
                    JsonObject::from([
                        ("record", JsonValue::from(id.as_str())),
                        ("lane", JsonValue::from(lane.as_str())),
                        ("role", JsonValue::from("content")),
                        (
                            "path",
                            named
                                .get(hash)
                                .map(|path| JsonValue::from(path.as_str()))
                                .unwrap_or(JsonValue::Null),
                        ),
                    ]),
                );
            }

            if lane == "env" {
                verify_sealed(id, lane, &payload, key_provider, &mut recorder);
            }
        }
    }

    // ===== Q2. EVERY HEAD FILE, ONE AT A TIME. =====
    let mut head_files: Vec<String> = Vec::new();
    match fs.read_dir("heads") {
        Ok(Some(entries)) => {
            head_files = entries
                .iter()
                .map(|entry| entry.name.to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".json"))
                .collect();
        }
        // ENOENT is a store with no heads yet — a real answer.
        Ok(None) => {}
        Err(error) => recorder.record(
            classify_checkpoint_error(&error),
            JsonObject::from([
                ("q", JsonValue::from("heads-enumerable")),
                ("kind", JsonValue::from("store")),
                (
                    "id",
                    JsonValue::from(store.paths.heads_dir.display().to_string()),
                ),
                ("detail", JsonValue::from(reason_checkpoint(&error))),
            ]),
            true,
        ),
    }

    for file in &head_files {
        let name = file.strip_suffix(".json").unwrap_or(file);
        let rel = format!("heads/{file}");
        let head = match fs.read_file(&rel, HEAD_BUDGET) {
            Ok(Some(bytes)) => match checkpoint_format::parse_json_bytes(&bytes) {
                Ok(head) => head,
                Err(error) => {
                    recorder.record(
                        classify_checkpoint_error(&error),
                        JsonObject::from([
                            ("q", JsonValue::from("head-file-readable")),
                            ("kind", JsonValue::from("head")),
                            ("id", JsonValue::from(name)),
                            ("detail", JsonValue::from(reason_checkpoint(&error))),
                        ]),
                        true,
                    );
                    continue;
                }
            },
            Ok(None) => {
                // Vanished between readdir and read (R3): ENOENT is not in
                // the cannot-tell set, so this is damaged, as in the JS.
                recorder.record(
                    VERIFY_DAMAGED,
                    JsonObject::from([
                        ("q", JsonValue::from("head-file-readable")),
                        ("kind", JsonValue::from("head")),
                        ("id", JsonValue::from(name)),
                        (
                            "detail",
                            JsonValue::from(
                                "ENOENT: no such file or directory (the head file vanished during the walk)",
                            ),
                        ),
                    ]),
                    true,
                );
                continue;
            }
            Err(error) => {
                recorder.record(
                    classify_checkpoint_error(&error),
                    JsonObject::from([
                        ("q", JsonValue::from("head-file-readable")),
                        ("kind", JsonValue::from("head")),
                        ("id", JsonValue::from(name)),
                        ("detail", JsonValue::from(reason_checkpoint(&error))),
                    ]),
                    true,
                );
                continue;
            }
        };
        let at = field(&head, "checkpoint_id").and_then(JsonValue::as_str);
        let Some(at) = at.filter(|at| !at.is_empty()) else {
            recorder.record(
                VERIFY_DAMAGED,
                JsonObject::from([
                    ("q", JsonValue::from("head-names-a-checkpoint")),
                    ("kind", JsonValue::from("head")),
                    ("id", JsonValue::from(name)),
                    (
                        "detail",
                        JsonValue::from("this head file names no checkpoint"),
                    ),
                ]),
                true,
            );
            continue;
        };
        let resolved = match RecordId::new(at) {
            Ok(rid) => store.records.read(&rid).map(|_| ()),
            Err(error) => Err(Error::Checkpoint(error)),
        };
        match resolved {
            Ok(()) => recorder.record(
                VERIFY_INTACT,
                JsonObject::from([
                    ("q", JsonValue::from("head-resolves")),
                    ("kind", JsonValue::from("head")),
                    ("id", JsonValue::from(name)),
                ]),
                true,
            ),
            Err(error) => {
                if error.code_string() == "record/missing" {
                    let missing = account_for_missing(&fs, store, OBJECT_RECORD, at);
                    recorder.record(
                        missing.state,
                        JsonObject::from([
                            ("q", JsonValue::from("head-resolves")),
                            ("kind", JsonValue::from("head")),
                            ("id", JsonValue::from(name)),
                            ("at", JsonValue::from(at)),
                            ("gone", missing.gone),
                            ("detail", JsonValue::from(missing.detail)),
                        ]),
                        true,
                    );
                    continue;
                }
                recorder.record(
                    classify_error(&error),
                    JsonObject::from([
                        ("q", JsonValue::from("head-resolves")),
                        ("kind", JsonValue::from("head")),
                        ("id", JsonValue::from(name)),
                        ("at", JsonValue::from(at)),
                        ("detail", JsonValue::from(reason(&error))),
                    ]),
                    true,
                );
            }
        }
    }

    // ===== Q3. THE JOURNAL. =====
    let mut journal_entries: JsonValue = JsonValue::Null;
    let mut journal_state = VERIFY_INTACT;
    match store.journal.entries() {
        Ok(entries) => {
            journal_entries = JsonValue::Int(entries.len() as i64);
            recorder.record(
                VERIFY_INTACT,
                JsonObject::from([
                    ("q", JsonValue::from("journal-readable")),
                    ("kind", JsonValue::from("journal")),
                    ("id", JsonValue::from("journal")),
                ]),
                true,
            );
        }
        Err(error) => {
            journal_state = classify_error(&error);
            recorder.record(
                journal_state,
                JsonObject::from([
                    ("q", JsonValue::from("journal-readable")),
                    ("kind", JsonValue::from("journal")),
                    ("id", JsonValue::from("journal")),
                    ("detail", JsonValue::from(reason(&error))),
                ]),
                true,
            );
        }
    }

    // ===== Q4. EVERY REFERENCED OBJECT, RE-HASHED. =====
    let object_order = referenced.order.clone();
    for hash in &object_order {
        let refs = referenced.map.get(hash).expect("order and map agree");
        let mut where_row = refs[0].clone();
        where_row.set("references", JsonValue::Int(refs.len() as i64));
        // `blobs.pathFor(hash)`: objects/<hh>/<hash>. A hostile hash that is
        // not a store-shaped name fails RootedDir path validation
        // (`fs/path-invalid`) instead of escaping the tree (hardening; the
        // JS path.join would follow it) — classify: damaged.
        let rel = match ContentHash::new(hash.as_str()) {
            Ok(valid) => format!("objects/{}/{}", &valid.as_str()[..2], valid.as_str()),
            Err(_) => match hash.len() >= 2 {
                true => format!("objects/{}/{}", &hash[..2], hash),
                false => format!("objects/{hash}/{hash}"),
            },
        };
        let base = |q: &str| -> JsonObject {
            let mut row = JsonObject::from([
                ("q", JsonValue::from(q)),
                ("kind", JsonValue::from(OBJECT_BLOB)),
                ("id", JsonValue::from(hash.as_str())),
            ]);
            for (key, value) in where_row.iter() {
                row.set(key, value.clone());
            }
            row
        };
        if !read_data {
            // --quick: PRESENCE ONLY, and presence is not integrity.
            match fs.metadata(&rel) {
                Ok(Some(_)) => recorder.record(
                    VERIFY_CANNOT_TELL,
                    {
                        let mut row = base("object-verifies");
                        row.set(
                            "detail",
                            JsonValue::from("present, contents NOT read (--quick)"),
                        );
                        row
                    },
                    false,
                ),
                Ok(None) => {
                    let missing = account_for_missing(&fs, store, OBJECT_BLOB, hash);
                    let mut row = base("object-present");
                    row.set("gone", missing.gone);
                    row.set("detail", JsonValue::from(missing.detail));
                    recorder.record(missing.state, row, true);
                }
                Err(error) => {
                    let mut row = base("object-present");
                    row.set("detail", JsonValue::from(reason_checkpoint(&error)));
                    recorder.record(classify_checkpoint_error(&error), row, true);
                }
            }
            continue;
        }

        match fs.hash_file(&rel, OBJECT_BUDGET) {
            Ok(Some((bytes, actual))) => {
                bytes_read += bytes;
                if actual != *hash {
                    let mut row = base("object-verifies");
                    row.set("actual", JsonValue::from(actual.as_str()));
                    row.set("bytes", JsonValue::Int(bytes as i64));
                    row.set(
                        "detail",
                        JsonValue::from(format!("the bytes at this address hash to {actual}")),
                    );
                    recorder.record(VERIFY_DAMAGED, row, true);
                    continue;
                }
                let mut row = JsonObject::from([
                    ("q", JsonValue::from("object-verifies")),
                    ("kind", JsonValue::from(OBJECT_BLOB)),
                    ("id", JsonValue::from(hash.as_str())),
                ]);
                row.set("bytes", JsonValue::Int(bytes as i64));
                recorder.record(VERIFY_INTACT, row, true);
            }
            Ok(None) => {
                let missing = account_for_missing(&fs, store, OBJECT_BLOB, hash);
                let mut row = base("object-present");
                row.set("gone", missing.gone);
                row.set("detail", JsonValue::from(missing.detail));
                recorder.record(missing.state, row, true);
            }
            Err(error)
                if error.code == "fs/type-mismatch"
                    && error.detail.get("actual") == Some(&JsonValue::from("directory")) =>
            {
                // JS: open() of a directory succeeds, the READ fails EISDIR —
                // cannot-tell. RootedDir refuses earlier and typed; the
                // verdict is mapped back onto the errno fact (crate docs).
                let mut row = base("object-verifies");
                row.set(
                    "detail",
                    JsonValue::from("EISDIR: illegal operation on a directory, read"),
                );
                recorder.record(VERIFY_CANNOT_TELL, row, true);
            }
            Err(error) => {
                let mut row = base("object-verifies");
                row.set("detail", JsonValue::from(reason_checkpoint(&error)));
                recorder.record(classify_checkpoint_error(&error), row, true);
            }
        }
    }

    // ===== Q5. ORPHANS — COUNTED, NEVER JUDGED. =====
    let (orphan_objects, orphan_bytes, orphan_unreadable) = count_orphans(&fs, store, &referenced);
    if let Some(unreadable) = &orphan_unreadable {
        recorder.record(
            VERIFY_CANNOT_TELL,
            JsonObject::from([
                ("q", JsonValue::from("objects-enumerable")),
                ("kind", JsonValue::from("store")),
                (
                    "id",
                    JsonValue::from(store.paths.objects_dir.display().to_string()),
                ),
                ("detail", JsonValue::from(unreadable.as_str())),
            ]),
            true,
        );
    }

    let state = recorder.worst();
    let elapsed = now() - started;
    Ok(JsonValue::Object(JsonObject::from([
        ("schema_version", JsonValue::Int(VERIFY_SCHEMA_VERSION)),
        (
            "store",
            JsonValue::from(store.paths.root.display().to_string()),
        ),
        ("state", JsonValue::from(state)),
        ("read_data", JsonValue::Bool(read_data)),
        ("key_supplied", JsonValue::Bool(key_provider.is_some())),
        (
            "checked",
            JsonValue::Object(JsonObject::from([
                ("records", JsonValue::Int(ids.len() as i64)),
                ("heads", JsonValue::Int(head_files.len() as i64)),
                ("objects", JsonValue::Int(referenced.order.len() as i64)),
                ("objects_digest", JsonValue::from(referenced.digest())),
                ("bytes_read", JsonValue::Int(bytes_read as i64)),
            ])),
        ),
        (
            "counts",
            JsonValue::Object(JsonObject::from([
                ("intact", JsonValue::Int(recorder.intact as i64)),
                ("damaged", JsonValue::Int(recorder.damaged as i64)),
                ("cannot-tell", JsonValue::Int(recorder.cannot_tell as i64)),
                ("retired", JsonValue::Int(recorder.retired as i64)),
            ])),
        ),
        (
            "journal",
            JsonValue::Object(JsonObject::from([
                ("state", JsonValue::from(journal_state)),
                ("entries", journal_entries),
            ])),
        ),
        (
            "orphans",
            JsonValue::Object(JsonObject::from([
                ("objects", JsonValue::Int(orphan_objects as i64)),
                ("bytes", JsonValue::Int(orphan_bytes as i64)),
                (
                    "unreadable",
                    orphan_unreadable
                        .map(JsonValue::from)
                        .unwrap_or(JsonValue::Null),
                ),
            ])),
        ),
        ("findings", JsonValue::Array(recorder.findings)),
        ("elapsed_ms", JsonValue::Int(elapsed as i64)),
    ])))
}

// ---- text render (renderVerify) ----------------------------------------------

const HEADLINE_INTACT: &str = "INTACT — every object read back exactly as it was written";
const HEADLINE_DAMAGED: &str = "DAMAGED — this store did not answer for all of its bytes";
const HEADLINE_CANNOT_TELL: &str =
    "CANNOT TELL — some questions could not be answered, so nothing is being claimed";

fn headline(state: &str) -> &str {
    match state {
        VERIFY_INTACT => HEADLINE_INTACT,
        VERIFY_DAMAGED => HEADLINE_DAMAGED,
        _ => HEADLINE_CANNOT_TELL,
    }
}

/// `formatBytes`: `{:.1}` except whole bytes, "?" for non-finite (the
/// integer model never produces it — kept for shape parity).
pub fn format_bytes(count: i64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = count as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < units.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{count} B")
    } else {
        format!("{value:.1} {}", units[unit])
    }
}

fn utf16_prefix(text: &str, units: usize) -> String {
    let mut taken = 0;
    let mut end = text.len();
    for (index, ch) in text.char_indices() {
        let width = ch.len_utf16();
        if taken + width > units {
            end = index;
            break;
        }
        taken += width;
    }
    text[..end].to_string()
}

/// `short(finding)`: `kind:id12` plus the path (the half a person reads) or
/// the lane name.
fn short(finding: &JsonValue) -> String {
    let id = match field(finding, "id") {
        Some(value) => crate::jsval::js_string(value),
        None => String::new(),
    };
    let kind = field(finding, "kind")
        .and_then(JsonValue::as_str)
        .unwrap_or("");
    let name = if kind == OBJECT_BLOB || kind == OBJECT_RECORD {
        utf16_prefix(&id, 12)
    } else {
        id
    };
    let path = field(finding, "path").and_then(JsonValue::as_str);
    let lane = field(finding, "lane").and_then(JsonValue::as_str);
    let references = field(finding, "references").and_then(JsonValue::as_int);
    let suffix = if let Some(path) = path {
        if references.is_some_and(|count| count > 1) {
            format!(
                " {path} (+{} more path(s) with these exact bytes)",
                references.unwrap_or(0) - 1
            )
        } else {
            format!(" {path}")
        }
    } else if let Some(lane) = lane {
        format!(" ({lane} lane)")
    } else {
        String::new()
    };
    format!("{kind}:{name}{suffix}")
}

/// `renderVerify(verdict)` — the text report, rendered FROM the verdict
/// object (one derivation, so terminal and JSON cannot disagree).
pub fn render_verify(verdict: &JsonValue) -> Vec<String> {
    let state = field(verdict, "state")
        .and_then(JsonValue::as_str)
        .unwrap_or("");
    let store = field(verdict, "store")
        .and_then(JsonValue::as_str)
        .unwrap_or("");
    let checked = field(verdict, "checked")
        .cloned()
        .unwrap_or(JsonValue::Null);
    let counts = field(verdict, "counts").cloned().unwrap_or(JsonValue::Null);
    let orphans = field(verdict, "orphans")
        .cloned()
        .unwrap_or(JsonValue::Null);
    // journal state is reported inside counts/findings, not separately.
    let num = |value: &JsonValue, key: &str| -> i64 {
        field(value, key).and_then(JsonValue::as_int).unwrap_or(0)
    };
    let read_data = field(verdict, "read_data")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);

    let mut lines = vec![format!("{store}: {}", headline(state))];
    lines.push(format!(
        "checked {} record(s), {} head(s), {} object(s){}",
        num(&checked, "records"),
        num(&checked, "heads"),
        num(&checked, "objects"),
        if read_data {
            format!(
                " — {} read and re-hashed",
                format_bytes(num(&checked, "bytes_read"))
            )
        } else {
            " — CONTENTS NOT READ (--quick): presence only, which is why nothing here says intact"
                .to_string()
        }
    ));
    lines.push(format!(
        "verdicts: intact {} · damaged {} · cannot-tell {} · retired {}",
        num(&counts, "intact"),
        num(&counts, "damaged"),
        num(&counts, "cannot-tell"),
        num(&counts, "retired")
    ));
    if num(&counts, "retired") > 0 {
        lines.push(format!(
            "{} object(s) are gone BY RETENTION, which the sweep's own receipts account for. That is the collector working, not damage.",
            num(&counts, "retired")
        ));
    }
    let orphan_unreadable = field(&orphans, "unreadable").and_then(JsonValue::as_str);
    if let Some(unreadable) = orphan_unreadable {
        lines.push(format!("orphans: NOT COUNTED — {unreadable}"));
    } else if num(&orphans, "objects") > 0 {
        lines.push(format!(
            "orphans: {} object(s), {} referenced by nothing — the collector's business, not damage (checkpoint gc)",
            num(&orphans, "objects"),
            format_bytes(num(&orphans, "bytes"))
        ));
    }

    let findings = field(verdict, "findings")
        .and_then(JsonValue::as_array)
        .map(|rows| rows.to_vec())
        .unwrap_or_default();
    if !findings.is_empty() {
        lines.push(String::new());
        for finding in findings.iter().take(FINDING_SAMPLE) {
            let fstate = field(finding, "state")
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            let q = field(finding, "q")
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            let detail = field(finding, "detail").and_then(JsonValue::as_str);
            lines.push(format!(
                "  [{fstate}] {q} {}{}",
                short(finding),
                detail.map(|d| format!(" — {d}")).unwrap_or_default()
            ));
        }
        if findings.len() > FINDING_SAMPLE {
            lines.push(format!(
                "  ... and {} more (--json carries every one)",
                findings.len() - FINDING_SAMPLE
            ));
        }
    }

    lines.push(String::new());
    if state == VERIFY_INTACT {
        lines.push(
            if num(&counts, "retired") > 0 {
                "Every object still here was read and hashed back to its own address, and what is gone is gone on purpose. Nothing here is a claim about your working tree — that is what checkpoint diff answers."
            } else {
                "Every referenced object was read and hashed back to its own address. Nothing here is a claim about your working tree — that is what checkpoint diff answers."
            }
            .to_string(),
        );
    } else if state == VERIFY_DAMAGED {
        lines.push("A damaged object cannot be repaired from inside this store: restore from a copy, or take the checkpoints that still verify. Nothing was moved, deleted or quarantined by this run.".to_string());
    } else {
        // THE KEY HINT ONLY WHERE THERE IS A LOCK.
        let needs_key = findings.iter().any(|row| {
            field(row, "q").and_then(JsonValue::as_str) == Some("sealed-entries-open")
                && field(row, "state").and_then(JsonValue::as_str) == Some(VERIFY_CANNOT_TELL)
        });
        lines.push(format!(
            "Nothing above says this store is damaged. It says these questions could not be answered{}{}.",
            if read_data {
                ""
            } else {
                " because --quick did not read the contents"
            },
            if needs_key {
                "; the sealed values need --key-file or CHECKPOINT_ENV_KEY"
            } else {
                ""
            }
        ));
    }
    lines
}
