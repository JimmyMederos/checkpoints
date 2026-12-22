use super::evidence::{
    account_for_missing, classify_checkpoint_error, classify_error, count_orphans, note_sealed,
    paths_by_hash, reason, reason_checkpoint, Live, Recorder, Referenced,
};

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::{ContentHash, RecordId};
use checkpoint_history::error::Error;
use checkpoint_history::lanes::{lane_blob_refs, open_lane, ENV_LANE};
use checkpoint_history::store::StoreReader;

use crate::jsval::field;
use crate::receipts::StoreFs;

use super::{
    CURRENT_HEAD_BUDGET, HEAD_BUDGET, OBJECT_BLOB, OBJECT_BUDGET, OBJECT_RECORD,
    VERIFY_CANNOT_TELL, VERIFY_DAMAGED, VERIFY_INTACT, VERIFY_SCHEMA_VERSION,
    VERIFY_UNKNOWN_SCHEMA,
};
/// `verify_store({store, registry, readData, now})`.
///
/// The registry is the store's own (`LaneRegistryReader::engine_lanes()`);
/// the registry is not a parameter. `now` is a millisecond clock (the
/// conformance corpus pins it, which
/// is why `elapsed_ms` is 0 there).
pub(super) fn verify_store(
    store: &StoreReader,
    read_data: bool,
    now: impl Fn() -> f64,
) -> Result<JsonValue, Error> {
    let started = now();
    let fs = StoreFs::open(&store.paths.root);
    // CLI admission validates the config before resolving keys. Direct users
    // of StoreReader also need to distinguish an unsupported format from damage.
    let config_budget = checkpoint_fs::budget::BudgetPolicy::from_env()?
        .apply(checkpoint_fs::ByteBudget::STORE_CONFIG);
    if let Some(bytes) = fs.read_file(checkpoint_format::config::STORE_FILE, config_budget)? {
        let root = store.paths.root.to_string_lossy();
        let config = std::str::from_utf8(&bytes).map_err(|_| {
            checkpoint_format::error::refusal(
                "store/config-unreadable",
                format!("store config at {root} is not valid UTF-8"),
                JsonObject::from([("root", JsonValue::from(root.as_ref()))]),
            )
        })?;
        checkpoint_format::config::decode_config(config, &root)?;
    }
    let live = Live::new(store, started);
    let mut recorder = Recorder::new();
    let mut referenced = Referenced::default();
    let mut lists = super::list::Lists::default();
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
                // `read(id)` hits the same id gate (`record/bad-id`).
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
                    // `has(parent)` hits the id gate too.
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
            let missing = account_for_missing(&fs, store, &live, OBJECT_RECORD, parent_id);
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

        // ===== Q1c. LANES: MANIFESTS AND CONTENT REFERENCES. =====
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

            let opened = open_lane(&store.blobs, &store.registry, &entry, lane).and_then(|open| {
                if let Some(list) = open.list {
                    lists.note(
                        store,
                        list,
                        id,
                        lane,
                        read_data,
                        &mut referenced,
                        &mut recorder,
                    )?;
                    return Ok(None);
                }
                Ok(Some(open.payload))
            });
            let payload = match opened {
                Ok(Some(payload)) => payload,
                Ok(None) => continue,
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

            if lane == ENV_LANE {
                note_sealed(id, lane, &payload, &mut recorder);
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
                // the cannot-tell set, so this is damaged.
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
        // Existing heads are unversioned. Respect an explicit version
        // before interpreting a tip written by a future head schema.
        if let Some(version) = field(&head, "schema_version") {
            let finding = match checkpoint_format::records::schema_version_major(version) {
                Some(1) => None,
                Some(_) => Some((
                    VERIFY_UNKNOWN_SCHEMA,
                    "head/unknown-schema-major",
                    "this head declares a newer schema",
                )),
                None => Some((
                    VERIFY_DAMAGED,
                    "head/invalid-schema-version",
                    "this head has an invalid schema_version",
                )),
            };
            if let Some((state, code, detail)) = finding {
                recorder.record(
                    state,
                    JsonObject::from([
                        ("q", JsonValue::from("head-schema-supported")),
                        ("kind", JsonValue::from("head")),
                        ("id", JsonValue::from(name)),
                        ("code", JsonValue::from(code)),
                        ("found", version.clone()),
                        ("detail", JsonValue::from(detail)),
                    ]),
                    true,
                );
                if state == VERIFY_UNKNOWN_SCHEMA {
                    continue;
                }
            }
        }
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
                    let missing = account_for_missing(&fs, store, &live, OBJECT_RECORD, at);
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

    // ===== Q2b. CURRENT-HEAD POINTER (OPTIONAL). =====
    // Absent is fine (a fresh store has no current head yet); a present file
    // must decode cleanly. Healthy stores record nothing here so counts and
    // findings stay unchanged.
    let current_head_file = checkpoint_format::layout::CURRENT_HEAD_FILE;
    match fs.read_file(current_head_file, CURRENT_HEAD_BUDGET) {
        Ok(Some(bytes)) => match std::str::from_utf8(&bytes) {
            Ok(text) => {
                if let Err(error) = checkpoint_format::heads::decode_current_head(text) {
                    recorder.record(
                        classify_checkpoint_error(&error),
                        JsonObject::from([
                            ("q", JsonValue::from("current-head-readable")),
                            ("kind", JsonValue::from("store")),
                            ("id", JsonValue::from(current_head_file)),
                            ("detail", JsonValue::from(reason_checkpoint(&error))),
                        ]),
                        true,
                    );
                }
            }
            Err(_) => {
                recorder.record(
                    VERIFY_DAMAGED,
                    JsonObject::from([
                        ("q", JsonValue::from("current-head-readable")),
                        ("kind", JsonValue::from("store")),
                        ("id", JsonValue::from(current_head_file)),
                        (
                            "detail",
                            JsonValue::from(format!(
                                "json/invalid-utf8: {current_head_file}: input is not valid UTF-8"
                            )),
                        ),
                    ]),
                    true,
                );
            }
        },
        Ok(None) => {}
        Err(error) => {
            recorder.record(
                classify_checkpoint_error(&error),
                JsonObject::from([
                    ("q", JsonValue::from("current-head-readable")),
                    ("kind", JsonValue::from("store")),
                    ("id", JsonValue::from(current_head_file)),
                    ("detail", JsonValue::from(reason_checkpoint(&error))),
                ]),
                true,
            );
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
    // Packs are loaded once. An object may live in a pack, loose, or both;
    // it verifies if ANY copy does (readers serve the first copy that
    // rehashes), and a damaged copy with no good one is damage.
    let pack_set = match store.blobs.pack_set() {
        Ok(set) => Some(set),
        Err(error) => {
            recorder.record(
                classify_checkpoint_error(&error),
                JsonObject::from([
                    ("q", JsonValue::from("packs-enumerable")),
                    ("kind", JsonValue::from("store")),
                    (
                        "id",
                        JsonValue::from(store.paths.objects_dir.join("pack").display().to_string()),
                    ),
                    ("detail", JsonValue::from(reason_checkpoint(&error))),
                ]),
                true,
            );
            None
        }
    };
    // An unreadable pack may hold anything: "not found" is then not an answer.
    // Neither is it when the pack folder itself could not be listed: every
    // pack is unread then.
    let pack_unreadable = pack_set.as_ref().is_none_or(|set| set.has_unreadable());
    let pack_cannot_tell = "not found loose, and a pack that could not be read may hold it";
    let object_order = referenced.order.clone();
    for hash in &object_order {
        let locs: Vec<checkpoint_cas::pack::Loc> =
            match (&pack_set, checkpoint_cas::pack::raw_from_hex(hash.as_str())) {
                (Some(set), Some(raw)) => set.locations(&raw).collect(),
                _ => Vec::new(),
            };
        let refs = referenced.map.get(hash).expect("order and map agree");
        let mut where_row = refs[0].clone();
        where_row.set("references", JsonValue::Int(refs.len() as i64));
        let rel = blob_rel(hash);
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
        if !read_data && !locs.is_empty() {
            // --quick, packed: presence from the pack index, no syscall.
            let mut row = base("object-verifies");
            row.set(
                "detail",
                JsonValue::from("present in a pack, contents NOT read (--quick)"),
            );
            recorder.record(VERIFY_CANNOT_TELL, row, false);
            continue;
        }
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
                Ok(None) if pack_unreadable => {
                    let mut row = base("object-present");
                    row.set("detail", JsonValue::from(pack_cannot_tell));
                    recorder.record(VERIFY_CANNOT_TELL, row, true);
                }
                Ok(None) => {
                    let missing = account_for_missing(&fs, store, &live, OBJECT_BLOB, hash);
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

        let mut packed_failure: Option<(&'static str, String)> = None;
        if let Some(set) = pack_set.as_ref().filter(|_| !locs.is_empty()) {
            let mut verified_len = None;
            for loc in &locs {
                let pack = set.pack(loc);
                match pack.read_entry(&loc.entry) {
                    Ok(bytes) => {
                        let actual = checkpoint_format::sha256_hex(&bytes);
                        if actual == *hash {
                            verified_len = Some(bytes.len() as u64);
                            break;
                        }
                        packed_failure.get_or_insert((
                            VERIFY_DAMAGED,
                            format!(
                                "the bytes of this object in pack {} hash to {actual}",
                                pack.name
                            ),
                        ));
                    }
                    Err(error) => {
                        packed_failure.get_or_insert((
                            VERIFY_CANNOT_TELL,
                            format!("pack {} could not be read: {error}", pack.name),
                        ));
                    }
                }
            }
            if let Some(len) = verified_len {
                bytes_read += len;
                let mut row = JsonObject::from([
                    ("q", JsonValue::from("object-verifies")),
                    ("kind", JsonValue::from(OBJECT_BLOB)),
                    ("id", JsonValue::from(hash.as_str())),
                ]);
                row.set("bytes", JsonValue::Int(len as i64));
                recorder.record(VERIFY_INTACT, row, true);
                continue;
            }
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
            Ok(None) if packed_failure.is_some() => {
                let (state, detail) = packed_failure.take().expect("checked");
                let mut row = base("object-verifies");
                row.set("detail", JsonValue::from(detail));
                recorder.record(state, row, true);
            }
            Ok(None) if pack_unreadable => {
                let mut row = base("object-present");
                row.set("detail", JsonValue::from(pack_cannot_tell));
                recorder.record(VERIFY_CANNOT_TELL, row, true);
            }
            Ok(None) => {
                let missing = account_for_missing(&fs, store, &live, OBJECT_BLOB, hash);
                let mut row = base("object-present");
                row.set("gone", missing.gone);
                row.set("detail", JsonValue::from(missing.detail));
                recorder.record(missing.state, row, true);
            }
            Err(error)
                if error.code == "fs/type-mismatch"
                    && error.detail.get("actual") == Some(&JsonValue::from("directory")) =>
            {
                // open() of a directory succeeds, the READ fails EISDIR —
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

    // ===== Q4b. THE PACKS THEMSELVES. =====
    let mut pack_report: Option<JsonValue> = None;
    if let Some(set) = &pack_set {
        for bad in &set.unreadable {
            recorder.record(
                match bad.cause {
                    checkpoint_cas::pack::UnreadablePackCause::Io
                    | checkpoint_cas::pack::UnreadablePackCause::Unsupported => VERIFY_CANNOT_TELL,
                    checkpoint_cas::pack::UnreadablePackCause::Malformed
                    | checkpoint_cas::pack::UnreadablePackCause::NotRegular => VERIFY_DAMAGED,
                },
                JsonObject::from([
                    ("q", JsonValue::from("pack-readable")),
                    ("kind", JsonValue::from("pack")),
                    ("id", JsonValue::from(bad.file_name.as_str())),
                    ("detail", JsonValue::from(bad.reason.as_str())),
                ]),
                true,
            );
        }
        if read_data {
            // Every entry's own header must agree with the index row.
            for pack in set.packs() {
                let mut entries: Vec<&checkpoint_cas::pack::IndexEntry> =
                    pack.index.entries.iter().collect();
                entries.sort_unstable_by_key(|entry| entry.offset);
                let mut listed = 0;
                for entry in entries {
                    let expected =
                        checkpoint_cas::pack::encode_entry_header(&entry.hash, entry.len);
                    let verdict = match pack.read_entry_header(entry) {
                        Ok(found) if found == expected => continue,
                        Ok(_) => (
                            VERIFY_DAMAGED,
                            "the entry header disagrees with the index".to_string(),
                        ),
                        Err(error) => (
                            VERIFY_CANNOT_TELL,
                            format!("the entry header could not be read: {error}"),
                        ),
                    };
                    recorder.record(
                        verdict.0,
                        JsonObject::from([
                            ("q", JsonValue::from("pack-entry-header")),
                            ("kind", JsonValue::from("pack")),
                            ("id", JsonValue::from(pack.name.as_str())),
                            (
                                "object",
                                JsonValue::from(checkpoint_cas::pack::hex_from_raw(&entry.hash)),
                            ),
                            ("detail", JsonValue::from(verdict.1)),
                        ]),
                        listed < 8,
                    );
                    listed += 1;
                }
            }
        }
        if !set.packs().is_empty() || !set.unreadable.is_empty() || !set.unknown.is_empty() {
            let names = |rows: Vec<String>| {
                JsonValue::Array(rows.into_iter().map(JsonValue::from).collect())
            };
            pack_report = Some(JsonValue::Object(JsonObject::from([
                ("count", JsonValue::Int(set.packs().len() as i64)),
                ("objects", JsonValue::Int(set.object_count() as i64)),
                (
                    "unreadable",
                    names(set.unreadable.iter().map(|u| u.file_name.clone()).collect()),
                ),
                // Unknown files are ignored by readers and reported here.
                ("unknown", names(set.unknown.clone())),
            ])));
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
    let mut counts = JsonObject::from([
        ("intact", JsonValue::Int(recorder.intact as i64)),
        ("damaged", JsonValue::Int(recorder.damaged as i64)),
        ("cannot-tell", JsonValue::Int(recorder.cannot_tell as i64)),
        ("retired", JsonValue::Int(recorder.retired as i64)),
    ]);
    if recorder.unknown_schema != 0 {
        counts.set(
            VERIFY_UNKNOWN_SCHEMA,
            JsonValue::Int(recorder.unknown_schema as i64),
        );
    }
    let mut report = JsonObject::from([
        ("schema_version", JsonValue::Int(VERIFY_SCHEMA_VERSION)),
        (
            "store",
            JsonValue::from(store.paths.root.display().to_string()),
        ),
        ("state", JsonValue::from(state)),
        ("read_data", JsonValue::Bool(read_data)),
        // This version takes no key; the field keeps the report's shape.
        ("key_supplied", JsonValue::Bool(false)),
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
        ("counts", JsonValue::Object(counts)),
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
    ]);
    // Only a store that has packs (or pack trouble) carries this key, so
    // every pre-pack store's report is byte-identical to before.
    if let Some(packs) = pack_report {
        report.set("packs", packs);
    }
    Ok(JsonValue::Object(report))
}

// ---- text render (renderVerify) ----------------------------------------------

/// `blobs.pathFor(hash)`: objects/<hh>/<hash>. A hostile hash that is not a
/// store-shaped name fails RootedDir path validation (`fs/path-invalid`)
/// instead of escaping the tree (hardening), and is classified damaged. Its
/// shard is its first two bytes only when they end on a character boundary,
/// so a hash starting with a multi-byte character never panics (#77).
fn blob_rel(hash: &str) -> String {
    match ContentHash::new(hash) {
        Ok(valid) => format!("objects/{}/{}", valid.shard(), valid.as_str()),
        Err(_) => match hash.get(..2) {
            Some(shard) => format!("objects/{shard}/{hash}"),
            None => format!("objects/{hash}/{hash}"),
        },
    }
}

#[cfg(test)]
mod blob_rel_tests {
    use super::blob_rel;

    #[test]
    fn a_hostile_hash_never_panics_and_a_valid_one_is_sharded() {
        let valid = "ab".repeat(32);
        assert_eq!(blob_rel(&valid), format!("objects/ab/{valid}"));
        assert_eq!(blob_rel("../x"), "objects/../../x");
        assert_eq!(blob_rel("a"), "objects/a/a");
        // A three-byte character: byte 2 is inside it.
        assert_eq!(blob_rel("\u{20ac}abc"), "objects/\u{20ac}abc/\u{20ac}abc");
    }
}
