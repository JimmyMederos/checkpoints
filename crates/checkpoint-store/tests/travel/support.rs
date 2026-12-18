use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::{parse_json, JsonObject, JsonValue};
use checkpoint_history::heads::HeadStoreReader;
use checkpoint_history::journal::JournalReader;
use checkpoint_history::records::RecordStoreReader;
use checkpoint_store::{
    apply_head_state, checkpoint, init_store, CheckpointArgs, HeadStore, Publisher,
};

/// 2026-08-17T20:53:20.000Z → rescue/fork date stamps `0817`.
pub(super) const FIXED_MS: u64 = 1_787_000_000_000;
pub(super) const FIXED_ISO: &str = "2026-08-17T20:53:20.000Z";

fn temp_root(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "ckpt-store-travel-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&path);
    path.join("store")
}

pub(super) struct Store {
    pub(super) root: PathBuf,
}

impl Store {
    pub(super) fn new(label: &str) -> Self {
        let root = temp_root(label);
        init_store(&root, "proj", "root", || FIXED_MS).unwrap();
        Store { root }
    }

    pub(super) fn publisher(&self) -> Publisher {
        Publisher::open(&self.root).unwrap()
    }

    pub(super) fn with_heads<T>(&self, f: impl FnOnce(HeadStore<'_>) -> T) -> T {
        f(HeadStore::new(&self.publisher()).with_now_epoch_ms(|| FIXED_MS))
    }

    pub(super) fn read_head_json(&self, name: &str) -> Option<JsonObject> {
        let encoded = checkpoint_format::heads::head_filename(name).unwrap();
        let bytes = std::fs::read(self.root.join("heads").join(encoded)).ok()?;
        Some(
            parse_json(std::str::from_utf8(&bytes).unwrap())
                .unwrap()
                .as_object()
                .unwrap()
                .clone(),
        )
    }

    pub(super) fn head_names_on_disk(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.root.join("heads"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.ends_with(".json"))
            .map(|name| name.trim_end_matches(".json").to_string())
            .collect();
        names.sort();
        names
    }

    pub(super) fn current_on_disk(&self) -> Option<String> {
        let bytes = std::fs::read(self.root.join("current-head.json")).ok()?;
        let value = parse_json(std::str::from_utf8(&bytes).unwrap()).unwrap();
        value
            .as_object()?
            .get("name")
            .and_then(JsonValue::as_str)
            .map(str::to_string)
    }

    pub(super) fn journal_rows(&self) -> Vec<JsonValue> {
        JournalReader::new(&self.root).scan().unwrap().rows
    }

    pub(super) fn journal_bytes(&self) -> Vec<u8> {
        std::fs::read(self.root.join("journal.jsonl")).unwrap()
    }

    /// Every record file's bytes, keyed by shard/name — the NAMES-NOT-BYTES
    /// pin's witness.
    pub(super) fn records_map(&self) -> BTreeMap<String, Vec<u8>> {
        let mut map = BTreeMap::new();
        for shard in std::fs::read_dir(self.root.join("records"))
            .into_iter()
            .flatten()
            .flatten()
        {
            for file in std::fs::read_dir(shard.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                map.insert(
                    format!(
                        "{}/{}",
                        shard.file_name().to_string_lossy(),
                        file.file_name().to_string_lossy()
                    ),
                    std::fs::read(file.path()).unwrap(),
                );
            }
        }
        map
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(self.root.parent().unwrap());
    }
}

use std::collections::BTreeMap;

pub(super) fn payload(tag: &str) -> JsonValue {
    JsonValue::Object(JsonObject::from([(
        "entries",
        JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(format!("{tag}.txt"))),
            ("digest", JsonValue::from("deadbeef")),
        ]))]),
    )]))
}

/// Save `lanes` on head `main` through the FULL verb.
pub(super) fn save(store: &Store, tag: &str, ts: &str) -> checkpoint_store::CheckpointReceipt {
    checkpoint(
        &store.publisher(),
        "proj",
        "root",
        || FIXED_MS,
        &CheckpointArgs {
            lanes: vec![("files".to_string(), payload(tag))],
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            ts,
            parent: None,
            head: None,
            promote: false,
            source_tree: None,
            message: None,
        },
    )
    .unwrap()
}

pub(super) fn save_env(store: &Store, ts: &str) -> checkpoint_store::CheckpointReceipt {
    checkpoint(
        &store.publisher(),
        "proj",
        "root",
        || FIXED_MS,
        &CheckpointArgs {
            lanes: vec![(
                "env".to_string(),
                JsonValue::Object(JsonObject::from([
                    ("capture_id", JsonValue::from("shared-capture")),
                    ("captured_at", JsonValue::from("2026-08-17T20:00:00.000Z")),
                    ("entries", JsonValue::Array(Vec::new())),
                ])),
            )],
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            ts,
            parent: None,
            head: None,
            promote: false,
            source_tree: None,
            message: None,
        },
    )
    .unwrap()
}

pub(super) fn save_on(
    store: &Store,
    head: &str,
    tag: &str,
    ts: &str,
) -> checkpoint_store::CheckpointReceipt {
    checkpoint(
        &store.publisher(),
        "proj",
        "root",
        || FIXED_MS,
        &CheckpointArgs {
            lanes: vec![("files".to_string(), payload(tag))],
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            ts,
            parent: None,
            head: Some(head),
            promote: false,
            source_tree: None,
            message: None,
        },
    )
    .unwrap()
}

/// Undo target summary of the Nth command row (1-based seq).
pub(super) fn command_summary(store: &Store, seq: i64) -> String {
    store
        .journal_rows()
        .into_iter()
        .find(|row| {
            row.as_object()
                .and_then(|r| r.get("seq"))
                .and_then(JsonValue::as_int)
                == Some(seq)
        })
        .and_then(|row| {
            row.as_object()
                .and_then(|r| r.get("summary"))
                .and_then(JsonValue::as_str)
                .map(str::to_string)
        })
        .unwrap()
}

pub(super) fn malformed_target_values() -> Vec<(&'static str, Option<JsonValue>, String)> {
    vec![
        ("missing", None, "undefined".to_string()),
        ("null", Some(JsonValue::Null), "null".to_string()),
        ("number", Some(JsonValue::Int(7)), "7".to_string()),
        ("boolean", Some(JsonValue::Bool(true)), "true".to_string()),
        ("array", Some(JsonValue::Array(Vec::new())), String::new()),
        (
            "object",
            Some(JsonValue::Object(JsonObject::new())),
            "[object Object]".to_string(),
        ),
        ("empty", Some(JsonValue::from("")), String::new()),
        ("short", Some(JsonValue::from("abc")), "abc".to_string()),
        (
            "nonhex",
            Some(JsonValue::from("g".repeat(64))),
            "g".repeat(64),
        ),
        (
            "uppercase",
            Some(JsonValue::from("A".repeat(64))),
            "A".repeat(64),
        ),
        (
            "long",
            Some(JsonValue::from("a".repeat(65))),
            "a".repeat(65),
        ),
    ]
}

pub(super) fn wanted_head(name: &str, checkpoint_id: Option<JsonValue>) -> JsonValue {
    let mut head = JsonObject::new();
    head.set("name", JsonValue::from(name));
    if let Some(checkpoint_id) = checkpoint_id {
        head.set("checkpoint_id", checkpoint_id);
    }
    head.set("promoted", JsonValue::Bool(false));
    head.set("forked_from", JsonValue::Null);
    JsonValue::Object(head)
}

pub(super) fn assert_bad_target_error(
    err: &checkpoint_format::CheckpointError,
    original: Option<&JsonValue>,
    display: &str,
    label: &str,
) {
    assert_eq!(err.code, "record/bad-id", "{label}");
    assert_eq!(
        err.message,
        format!("not a checkpoint id: {display}"),
        "{label}"
    );
    assert_eq!(
        err.detail,
        JsonObject::from([("id", original.cloned().unwrap_or(JsonValue::Null))]),
        "{label}"
    );
}

pub(super) fn apply_snapshot(
    store: &Store,
    state: &JsonObject,
) -> Result<checkpoint_store::ApplyReceipt, checkpoint_format::CheckpointError> {
    let publisher = store.publisher();
    let paths = publisher.paths();
    let heads = HeadStore::new(&publisher).with_now_epoch_ms(|| FIXED_MS);
    let reader = HeadStoreReader::new(&paths.heads_dir, &paths.current_file);
    let records = RecordStoreReader::new(&paths.records_dir);
    apply_head_state(&heads, &reader, &records, &store.root, state)
}
