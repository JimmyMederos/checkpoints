//! Reachability — an independent re-derivation of `reachability.mjs`
//! (`collectRoots` + `reachableObjects`) over the scan, sharing its
//! vocabulary and its governing asymmetry: this walk may conclude
//! "reachable" from evidence and "unreachable" only from a COMPLETE walk.
//!
//! Deliberate, safe-direction divergences from the frozen JS, each recorded
//! in the lane report:
//!
//! - **The walk CONTINUES past the first unreadable object** instead of
//!   returning at it (`reachableObjects` returns `cannotTell(...)` on the
//!   first failure, `reachability.mjs:199-209`). Recovery needs the whole
//!   picture: every failure is collected into `reasons` (bounded), the walk
//!   stays `complete: false`, and the partial object set is honestly
//!   labeled. `reason` carries the FIRST failure, JS-parity for corpus
//!   comparison. A continued incomplete walk never claims completeness.
//! - **No journal horizon.** `collectRoots` takes a `journalHorizon`
//!   predicate (`reachability.mjs:306`; armed per
//!   `JOURNAL_HORIZON_ARMED = true`, `reachability.mjs:91`). The horizon is
//!   a retention decision — what a consented sweep may free. Recovery is
//!   not a sweep: declining to root old undo history would only ever lose
//!   data here. Every journal snapshot roots.
//! - **Lane knowledge is hard-coded to the v1 built-ins** (`files`,
//!   `env`, `state`) rather than a registry: files manifests enumerate
//!   `payload.entries[].hash` where `kind == "file"`
//!   (`files-lane.mjs:1072-1079`); env and state declare empty blob graphs
//!   (`env-lane.mjs:189`, `state-lane.mjs:297`). Any other lane is
//!   `lane-unknown` — an unknown graph, never "nothing to keep"
//!   (`reachability.mjs:236`).

use std::collections::{BTreeMap, BTreeSet};

use checkpoint_format::{parse_json_bytes, sha256_hex, JsonObject, JsonValue};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_fs::{ByteBudget, RootedDir};

use crate::scan::StoreScan;
use crate::verdict::State;

/// Object kinds (`OBJECT_RECORD`/`OBJECT_BLOB`).
pub const OBJECT_RECORD: &str = "record";
pub const OBJECT_BLOB: &str = "blob";

/// Root labels (`ROOT_HEAD` … `ROOT_RESTORE_INTENT`).
pub const ROOT_HEAD: &str = "head";
pub const ROOT_CURRENT: &str = "current-head";
pub const ROOT_PROMOTED: &str = "promoted-pin";
pub const ROOT_JOURNAL: &str = "journal";
pub const ROOT_RESTORE_INTENT: &str = "restore-intent";

/// `JOURNAL_SNAPSHOT_KEYS` — both halves, always (`reachability.mjs:66`).
pub const JOURNAL_SNAPSHOT_KEYS: [&str; 2] = ["inverse", "forward"];

/// The cap on collected cannot-tell reasons: the walk continues past
/// failures, so a hostile store could otherwise stack unbounded reason rows.
/// Past the cap the count keeps rising but the list stops growing.
pub const MAX_REASONS: usize = 64;

/// One root: why it is one, and what it names.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Root {
    pub kind: String,
    pub name: String,
    pub checkpoint_id: String,
}

/// One reachable object.
#[derive(Debug, Clone)]
pub struct ReachObject {
    pub kind: String,
    pub id: String,
    pub bytes: u64,
    pub roots: BTreeSet<String>,
}

/// One reason the walk could not answer.
#[derive(Debug, Clone)]
pub struct CannotTell {
    pub reason: String,
    pub detail: JsonObject,
}

/// The walk's answer.
#[derive(Debug, Default)]
pub struct Reachability {
    pub complete: bool,
    /// First failure, JS-parity (`reachableObjects` returns at the first).
    pub reason: Option<String>,
    pub reason_detail: Option<JsonObject>,
    /// Every failure, bounded at MAX_REASONS.
    pub reasons: Vec<CannotTell>,
    pub reasons_truncated: bool,
    pub objects: BTreeMap<String, ReachObject>,
    pub records: u64,
    pub roots: Vec<Root>,
    /// Roots could not even be enumerated (heads/journal/current unreadable).
    pub roots_complete: bool,
}

impl Reachability {
    fn fail(&mut self, reason: &str, detail: JsonObject) {
        if self.reason.is_none() {
            self.reason = Some(reason.to_string());
            self.reason_detail = Some(detail.clone());
        }
        if self.reasons.len() < MAX_REASONS {
            self.reasons.push(CannotTell {
                reason: reason.to_string(),
                detail,
            });
        } else {
            self.reasons_truncated = true;
        }
    }
}

/// `collectRoots` (`reachability.mjs:306-438`) over the scan: heads (+ their
/// promoted pins), current-head, journal inverse+forward snapshots, and the
/// restore intent's rescue head. Unreadable enumerations make the ROOT SET
/// itself cannot-tell, never shorter.
pub fn collect_roots(scan: &StoreScan) -> (Vec<Root>, Option<CannotTell>) {
    let mut roots = Vec::new();
    let mut seen = BTreeSet::new();
    let mut add = |kind: &str, name: &str, checkpoint_id: &str| {
        if checkpoint_id.is_empty() {
            return;
        }
        let key = format!("{kind}:{name}:{checkpoint_id}");
        if seen.insert(key) {
            roots.push(Root {
                kind: kind.to_string(),
                name: name.to_string(),
                checkpoint_id: checkpoint_id.to_string(),
            });
        }
    };

    // Heads enumeration. An unreadable heads dir is an unknown store, not
    // an empty one (`heads.mjs:119`; MUTANT:head-list-swallows-unreadable).
    if scan.heads_dir.state.is_unreadable() {
        return (
            roots,
            Some(cannot_tell(
                "heads-unreadable",
                state_detail(&scan.heads_dir.state),
            )),
        );
    }
    for head in &scan.heads {
        match (&head.state, &head.head) {
            (State::Intact, Some(decoded)) => {
                add(ROOT_HEAD, &decoded.name, &decoded.checkpoint_id);
                if decoded.promoted {
                    add(ROOT_PROMOTED, &decoded.name, &decoded.checkpoint_id);
                }
            }
            // A head that is present but does not parse: the JS `list()`
            // throws on it, so the whole enumeration is unreadable
            // (`reachability.mjs:323-329`). Missing head files are not a
            // state: heads on disk are the enumeration.
            (state, _) if state.is_damaged() || state.is_unreadable() => {
                return (
                    roots,
                    Some(cannot_tell("heads-unreadable", state_detail(state))),
                );
            }
            _ => {}
        }
    }

    // current-head: absent is a real state; damaged/unreadable is
    // cannot-tell (`reachability.mjs:344-354`). A current name whose head is
    // genuinely absent is a real state too (dangling) and contributes
    // nothing — only an UNREADABLE named head is cannot-tell
    // (`readHeadForRoot`, `reachability.mjs:117-127`).
    match (&scan.current_head, &scan.current_name) {
        (State::Intact, Some(name)) => {
            match scan
                .heads
                .iter()
                .find(|h| h.head.as_ref().map(|d| d.name.as_str()) == Some(name.as_str()))
            {
                Some(found) => {
                    if let Some(decoded) = &found.head {
                        add(ROOT_CURRENT, name, &decoded.checkpoint_id);
                    }
                }
                None => { /* dangling current: real state, no root */ }
            }
        }
        (State::Absent, _) => {}
        (state, _) => {
            return (
                roots,
                Some(cannot_tell("current-head-unreadable", state_detail(state))),
            );
        }
    }

    // The journal is a root — both snapshot keys, every entry, no horizon
    // (module docs). A torn-interior journal is unreadable as a root source
    // (`journal-unreadable`); a tolerated torn tail is not. Retention
    // truncated by the journal-row-bytes cap means the rows held are a
    // PREFIX of the journal — rooting on a subset silently would be a lie,
    // so the truncation is cannot-tell with the operator override named.
    match &scan.journal.state {
        State::Absent | State::Intact => {
            if scan.journal.rows_truncated {
                return (
                    roots,
                    Some(cannot_tell(
                        "journal-rows-truncated",
                        JsonObject::from([(
                            "detail",
                            JsonValue::from(format!(
                                "journal holds {} intact rows but retention stopped at the journal-row-bytes budget; only {} rows could be rooted on; {}",
                                scan.journal.intact_rows,
                                scan.journal.rows.len(),
                                checkpoint_fs::budget::override_hint("journal-row-bytes")
                            )),
                        )]),
                    )),
                );
            }
            for entry in &scan.journal.rows {
                let Some(object) = entry.as_object() else {
                    // `journal-entry-malformed` (reachability.mjs:383-385).
                    return (
                        roots,
                        Some(cannot_tell(
                            "journal-entry-malformed",
                            JsonObject::from([("got", JsonValue::from("non-object"))]),
                        )),
                    );
                };
                let command = object
                    .get("command")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("command");
                for key in JOURNAL_SNAPSHOT_KEYS {
                    let snapshot = object.get(key);
                    match snapshot {
                        // Recognized absence (`reachability.mjs:401`).
                        None | Some(JsonValue::Null) => continue,
                        Some(JsonValue::Object(snapshot)) => {
                            let Some(heads) = snapshot.get("heads").and_then(JsonValue::as_object)
                            else {
                                return (
                                    roots,
                                    Some(cannot_tell(
                                        "journal-snapshot-malformed",
                                        JsonObject::from([
                                            (
                                                "seq",
                                                object
                                                    .get("seq")
                                                    .cloned()
                                                    .unwrap_or(JsonValue::Null),
                                            ),
                                            ("key", JsonValue::from(key)),
                                        ]),
                                    )),
                                );
                            };
                            for (name, head) in heads.iter() {
                                if let Some(id) = head
                                    .as_object()
                                    .and_then(|h| h.get("checkpoint_id"))
                                    .and_then(JsonValue::as_str)
                                {
                                    add(ROOT_JOURNAL, &format!("{command}:{name}"), id);
                                }
                            }
                        }
                        _ => {
                            return (
                                roots,
                                Some(cannot_tell(
                                    "journal-snapshot-malformed",
                                    JsonObject::from([
                                        (
                                            "seq",
                                            object.get("seq").cloned().unwrap_or(JsonValue::Null),
                                        ),
                                        ("key", JsonValue::from(key)),
                                    ]),
                                )),
                            );
                        }
                    }
                }
            }
        }
        state => {
            return (
                roots,
                Some(cannot_tell("journal-unreadable", state_detail(state))),
            );
        }
    }

    // A restore still in flight roots its rescue head
    // (`reachability.mjs:422-436`).
    match (&scan.restore_intent, &scan.restore_intent_value) {
        (State::Intact, Some(intent)) => {
            if let Some(rescue) = intent.get("rescue_head").and_then(JsonValue::as_str) {
                match scan
                    .heads
                    .iter()
                    .find(|h| h.head.as_ref().map(|d| d.name.as_str()) == Some(rescue))
                {
                    Some(found) => match (&found.state, &found.head) {
                        (State::Intact, Some(decoded)) => {
                            add(ROOT_RESTORE_INTENT, rescue, &decoded.checkpoint_id)
                        }
                        (state, _) if state.is_damaged() || state.is_unreadable() => {
                            return (
                                roots,
                                Some(cannot_tell("head-unreadable", state_detail(state))),
                            );
                        }
                        _ => {}
                    },
                    None => { /* rescue head genuinely gone: real state */ }
                }
            }
        }
        (State::Absent, _) => {}
        (state, _) => {
            return (
                roots,
                Some(cannot_tell(
                    "restore-intent-unreadable",
                    state_detail(state),
                )),
            );
        }
    }

    (roots, None)
}

/// `reachableObjects` (`reachability.mjs:138-290`) over the scan, continued
/// past failures (module docs). `root` is needed to read lane manifests —
/// the manifest bytes are data, not scan members.
pub fn reachable_objects<D: DirHandle>(
    scan: &StoreScan,
    root: &RootedDir<D>,
    roots: &[Root],
    policy: &BudgetPolicy,
) -> Reachability {
    let mut walk = Reachability {
        complete: false,
        roots_complete: true,
        ..Reachability::default()
    };

    let mut frontier: Vec<(String, String)> = roots
        .iter()
        .map(|r| (r.checkpoint_id.clone(), format!("{}:{}", r.kind, r.name)))
        .collect();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let mut counted: BTreeSet<String> = BTreeSet::new();

    while let Some((id, label)) = frontier.pop() {
        // The JS seen-key is (id, label): a record is re-entered once per
        // root that reaches it so its objects collect every reason they are
        // kept (`reachability.mjs:191-193`). This also bounds any cycle.
        if !seen.insert((id.clone(), label.clone())) {
            continue;
        }
        // Resolve the reference: by verified id (authentic_records), or by
        // filed id when the filed record is authentic-but-misfiled (the JS
        // `readRecord(id)` verifies CONTENT hashes and answers the content's
        // id — a record at the wrong filename still reads).
        let resolved = scan.authentic_records.get(&id).copied().or_else(|| {
            scan.records
                .iter()
                .position(|r| r.filed_id == id && r.state == State::Authentic)
        });
        let Some(index) = resolved else {
            // Absent vs present-but-unreadable/damaged are different facts
            // (`reachability.mjs:199-209`). And both differ from a third:
            // when the records DIR never enumerated, "not in the scan" is
            // not absence, it is not-looking — record-unreadable, never
            // record-pruned-or-absent.
            if scan.records_dir.state.is_unreadable() {
                walk.fail(
                    "record-unreadable",
                    JsonObject::from([
                        ("id", JsonValue::from(id.clone())),
                        ("code", state_code(&scan.records_dir.state)),
                    ]),
                );
            } else if let Some(found) = scan
                .records
                .iter()
                .find(|r| r.filed_id == id || r.verified_id.as_deref() == Some(id.as_str()))
            {
                walk.fail(
                    "record-unreadable",
                    JsonObject::from([
                        ("id", JsonValue::from(id.clone())),
                        ("code", state_code(&found.state)),
                    ]),
                );
            } else {
                walk.fail(
                    "record-pruned-or-absent",
                    JsonObject::from([("id", JsonValue::from(id.clone()))]),
                );
            }
            continue;
        };
        let record = &scan.records[index];
        let verified_id = record
            .verified_id
            .clone()
            .expect("authentic records carry their verified id");
        if counted.insert(verified_id.clone()) {
            walk.records += 1;
        }
        note(&mut walk, OBJECT_RECORD, &verified_id, record.bytes, &label);

        let value = record
            .record
            .as_ref()
            .expect("authentic records carry their value");
        if let Some(lanes) = value.get("lanes").and_then(JsonValue::as_object) {
            for (lane_name, lane_entry) in lanes.iter() {
                let manifest_hash = lane_entry
                    .as_object()
                    .and_then(|e| e.get("manifest_hash"))
                    .and_then(JsonValue::as_str);
                let Some(manifest_hash) = manifest_hash.filter(|h| !h.is_empty()) else {
                    walk.fail(
                        "lane-entry-malformed",
                        JsonObject::from([
                            ("id", JsonValue::from(verified_id.clone())),
                            ("lane", JsonValue::from(lane_name)),
                        ]),
                    );
                    continue;
                };
                note_blob_ref(scan, &mut walk, manifest_hash, &label);

                // An unknown lane is an unknown graph (`reachability.mjs:236`).
                let known = matches!(lane_name, "files" | "env" | "state");
                if !known {
                    walk.fail(
                        "lane-unknown",
                        JsonObject::from([
                            ("id", JsonValue::from(verified_id.clone())),
                            ("lane", JsonValue::from(lane_name)),
                        ]),
                    );
                    continue;
                }
                if lane_name == "files" {
                    match read_files_manifest_blob_refs(root, scan, manifest_hash, policy) {
                        Ok(hashes) => {
                            for hash in hashes {
                                note_blob_ref(scan, &mut walk, &hash, &label);
                            }
                        }
                        Err(detail) => walk.fail("lane-manifest-unreadable", detail),
                    }
                }
                // env/state declare explicitly empty blob graphs
                // (`env-lane.mjs:189`, `state-lane.mjs:297`).
            }
        }

        // EVERY parent (`reachability.mjs:278-282`); per-path revisits are
        // stopped by the seen-set, diamonds are legal, and an authentic
        // cycle is unconstructible (a record's parents feed its id), so the
        // walk is finite by construction on authentic data.
        if let Some(parents) = value.get("parents").and_then(JsonValue::as_array) {
            for parent in parents {
                if let Some(parent) = parent.as_str().filter(|p| !p.is_empty()) {
                    frontier.push((parent.to_string(), label.clone()));
                }
            }
        }
    }

    walk.roots = roots.to_vec();
    walk.complete = walk.reasons.is_empty();
    walk
}

/// Read a FILES manifest blob and enumerate its content refs
/// (`files-lane.mjs:1072-1079`: only `kind == "file"` entries with a string
/// hash). The blob is re-hashed on read exactly like a CAS read — a corrupt
/// manifest is `lane-manifest-unreadable`, never trusted.
fn read_files_manifest_blob_refs<D: DirHandle>(
    root: &RootedDir<D>,
    scan: &StoreScan,
    manifest_hash: &str,
    policy: &BudgetPolicy,
) -> Result<Vec<String>, JsonObject> {
    let rel = format!(
        "objects/{}/{}",
        &manifest_hash[..2.min(manifest_hash.len())],
        manifest_hash
    );
    let detail_with = |code: &str| {
        JsonObject::from([
            ("lane", JsonValue::from("files")),
            ("manifest_hash", JsonValue::from(manifest_hash)),
            ("code", JsonValue::from(code)),
        ])
    };
    let budget = policy.apply(ByteBudget::FILES_MANIFEST);
    let loose = root.read_file_bounded(&rel, budget);
    // A loose copy that rehashes wins; otherwise a packed copy is tried
    // before the loose outcome (absent, unreadable, or wrong bytes) stands.
    let loose_verifies = matches!(&loose, Ok(Some(bytes)) if sha256_hex(bytes) == manifest_hash);
    let packed = if loose_verifies {
        None
    } else {
        scan.packed_sources.get(manifest_hash).and_then(|source| {
            crate::pack::read_packed(
                root,
                &source.rel_path,
                source.offset,
                source.len,
                budget.bytes,
            )
            .ok()
            .flatten()
        })
    };
    let bytes = match (packed, loose) {
        (Some(bytes), _) => bytes,
        (None, Ok(Some(bytes))) => bytes,
        (None, Ok(None)) => return Err(detail_with("ENOENT")),
        (None, Err(error)) => return Err(detail_with(error.code)),
    };
    // The walk already noted this blob; re-hash anyway because the note
    // only covers what is on disk under the name, and a corrupt manifest
    // must not be parsed as if it were the named one (cas.mjs:134).
    if sha256_hex(&bytes) != manifest_hash {
        return Err(detail_with("cas/corrupt-object"));
    }
    let manifest = match parse_json_bytes(&bytes) {
        Ok(value) => value,
        Err(error) => return Err(detail_with(error.code)),
    };
    let Some(payload) = manifest
        .as_object()
        .and_then(|m| m.get("payload"))
        .and_then(JsonValue::as_object)
    else {
        return Err(detail_with("lane/blob-refs-malformed"));
    };
    let Some(entries) = payload.get("entries").and_then(JsonValue::as_array) else {
        // blobRefs returns null for an unreadable payload shape
        // (`files-lane.mjs:1073`) → lane-cannot-enumerate.
        return Err(JsonObject::from([
            ("lane", JsonValue::from("files")),
            ("manifest_hash", JsonValue::from(manifest_hash)),
            ("code", JsonValue::from("lane-cannot-enumerate")),
        ]));
    };
    let mut hashes = Vec::new();
    for entry in entries {
        let object = entry.as_object();
        if object
            .and_then(|e| e.get("kind"))
            .and_then(JsonValue::as_str)
            == Some("file")
        {
            if let Some(hash) = object
                .and_then(|e| e.get("hash"))
                .and_then(JsonValue::as_str)
                .filter(|h| !h.is_empty())
            {
                hashes.push(hash.to_string());
            }
        }
    }
    Ok(hashes)
}

/// Note a blob reference: present on disk → marked with its size; absent →
/// `object-unreadable` with ENOENT, exactly the JS (`sizeOf`,
/// `reachability.mjs:147-158` — an unreadable object size is never coerced
/// to 0). A blob on disk that failed authentication still carries its size
/// and is marked reachable (the walk's job is to name what must be KEPT,
/// and corrupt bytes at a referenced address are still the only copy), but
/// the failure is recorded: the mark set is not proof of integrity.
fn note_blob_ref(scan: &StoreScan, walk: &mut Reachability, hash: &str, label: &str) {
    let found = scan
        .blobs
        .iter()
        .find(|b| b.filed_hash.as_deref() == Some(hash) || b.actual_hash.as_deref() == Some(hash));
    match found {
        Some(blob) => {
            note(walk, OBJECT_BLOB, hash, blob.bytes, label);
            if blob.state.is_unreadable() {
                walk.fail(
                    "object-unreadable",
                    JsonObject::from([
                        ("kind", JsonValue::from(OBJECT_BLOB)),
                        ("id", JsonValue::from(hash)),
                        ("code", state_code(&blob.state)),
                    ]),
                );
            }
        }
        None => {
            // As with records: when the objects dir never enumerated, "not
            // in the scan" is not-looking, not absence.
            let code = if scan.objects_dir.state.is_unreadable() {
                state_code(&scan.objects_dir.state)
            } else {
                JsonValue::from("ENOENT")
            };
            walk.fail(
                "object-unreadable",
                JsonObject::from([
                    ("kind", JsonValue::from(OBJECT_BLOB)),
                    ("id", JsonValue::from(hash)),
                    ("code", code),
                ]),
            );
        }
    }
}

fn note(walk: &mut Reachability, kind: &str, id: &str, bytes: u64, label: &str) {
    let key = format!("{kind}:{id}");
    match walk.objects.get_mut(&key) {
        Some(existing) => {
            existing.roots.insert(label.to_string());
        }
        None => {
            walk.objects.insert(
                key,
                ReachObject {
                    kind: kind.to_string(),
                    id: id.to_string(),
                    bytes,
                    roots: BTreeSet::from([label.to_string()]),
                },
            );
        }
    }
}

fn cannot_tell(reason: &str, detail: JsonObject) -> CannotTell {
    CannotTell {
        reason: reason.to_string(),
        detail,
    }
}

fn state_code(state: &State) -> JsonValue {
    match state {
        State::Damaged { code, .. } | State::Unreadable { code, .. } => {
            JsonValue::from(code.clone())
        }
        _ => JsonValue::from("unknown"),
    }
}

fn state_detail(state: &State) -> JsonObject {
    match state {
        State::Damaged { code, detail } | State::Unreadable { code, detail } => JsonObject::from([
            ("code", JsonValue::from(code.clone())),
            ("detail", JsonValue::from(detail.clone())),
        ]),
        _ => JsonObject::from([("code", JsonValue::from("unknown"))]),
    }
}
