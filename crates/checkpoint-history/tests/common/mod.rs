//! Shared store-fixture builder for the history crate's tests.
//!
//! Everything here writes bytes EXACTLY as the engine does:
//! records follow the `RecordStore.mint` draft shape and hash law, heads the
//! `HeadStore.create` shape, journal rows are `canonicalize(row) + "\n"`,
//! blobs land at `objects/<hh>/<hash>`. The readers under test then see a
//! store that is indistinguishable from one the engine wrote.
//!
//! Compiled into each integration binary, so any one binary sees helpers the
//! others use as dead code; the allowance is module-wide on purpose.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use checkpoint_format::canonical::canonical_bytes;
use checkpoint_format::heads::head_filename;
use checkpoint_format::layout::{layout, StorePaths};
use checkpoint_format::records::{compute_id, compute_integrity};
use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_history::RecordStoreReader;

/// A minted record: its id and the exact object that was written.
/// (Not every consuming test binary reads every field.)
#[allow(dead_code)]
pub struct Minted {
    pub id: String,
    pub short_serial: String,
    pub record: JsonObject,
}

/// Test shorthand: `value[key]` for both value and object, panicking with
/// context when the key is absent (fixtures always carry what they read).
pub trait Get {
    fn g(&self, key: &str) -> &JsonValue;
}

impl Get for JsonValue {
    fn g(&self, key: &str) -> &JsonValue {
        self.as_object()
            .and_then(|o| o.get(key))
            .unwrap_or_else(|| panic!("missing key {key:?} in {self:?}"))
    }
}

impl Get for JsonObject {
    fn g(&self, key: &str) -> &JsonValue {
        self.get(key)
            .unwrap_or_else(|| panic!("missing key {key:?}"))
    }
}

/// A unique temporary store root, created with the layout directories.
pub fn temp_store(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "ckpt-history-test-{}-{}-{}-{}",
        tag,
        std::process::id(),
        {
            // The clock alone is not unique (a coarse Windows timer gives two
            // parallel tests the same reading); this counter is.
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        },
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let paths = layout(&root);
    std::fs::create_dir(&root).unwrap();
    for dir in [
        &paths.objects_dir,
        &paths.records_dir,
        &paths.heads_dir,
        &paths.tmp_dir,
    ] {
        std::fs::create_dir_all(dir).unwrap();
    }
    root
}

pub fn paths_of(root: &Path) -> StorePaths {
    layout(root)
}

/// Mint a record exactly as `RecordStore.mint` does: draft without derived
/// keys, id = content hash of the draft, serial derived from the CURRENT id
/// population, integrity last. `salt` goes into `producer.version` so
/// repeated mints with the same `ts`/`parents` still get distinct ids.
pub fn mint_record(
    paths: &StorePaths,
    ts: &str,
    parents: &[&str],
    lanes: JsonObject,
    salt: &str,
) -> Minted {
    let draft = JsonObject::from([
        ("schema_version", JsonValue::from("1.0")),
        ("project_id", JsonValue::from("test-project")),
        ("root_id", JsonValue::from("test-root")),
        (
            "producer",
            JsonValue::Object(JsonObject::from([
                ("app", JsonValue::from("checkpoint-history-tests")),
                ("version", JsonValue::from(salt)),
            ])),
        ),
        ("ts", JsonValue::from(ts)),
        (
            "parents",
            JsonValue::Array(parents.iter().map(|p| JsonValue::from(*p)).collect()),
        ),
        ("timeline_id", JsonValue::from("default")),
        ("lanes", JsonValue::Object(lanes)),
    ]);
    let id = compute_id(&draft).unwrap().to_string();
    // The serial is minted against the store BEFORE this record is written.
    let reader = RecordStoreReader::new(&paths.records_dir);
    let short_serial = reader.mint_serial(&id).unwrap();
    let mut record = draft;
    record.set("id", JsonValue::from(id.as_str()));
    record.set("short_serial", JsonValue::from(short_serial.as_str()));
    let integrity = compute_integrity(&record).unwrap().to_string();
    record.set("integrity", JsonValue::from(integrity.as_str()));

    let shard = paths.records_dir.join(&id[..2]);
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(
        shard.join(format!("{id}.json")),
        canonical_bytes(&JsonValue::Object(record.clone())).unwrap(),
    )
    .unwrap();
    Minted {
        id,
        short_serial,
        record,
    }
}

/// Write a head exactly as `HeadStore.create` does.
pub fn write_head(
    paths: &StorePaths,
    name: &str,
    checkpoint_id: &str,
    promoted: bool,
    forked_from: Option<&str>,
    at: &str,
) {
    let head = JsonObject::from([
        ("name", JsonValue::from(name)),
        ("checkpoint_id", JsonValue::from(checkpoint_id)),
        ("promoted", JsonValue::Bool(promoted)),
        (
            "forked_from",
            forked_from.map(JsonValue::from).unwrap_or(JsonValue::Null),
        ),
        ("created_at", JsonValue::from(at)),
        ("updated_at", JsonValue::from(at)),
    ]);
    std::fs::create_dir_all(&paths.heads_dir).unwrap();
    std::fs::write(
        paths.heads_dir.join(head_filename(name).unwrap()),
        canonical_bytes(&JsonValue::Object(head)).unwrap(),
    )
    .unwrap();
}

/// Point the current-head file at `name` (`HeadStore.setCurrent`).
pub fn write_current(paths: &StorePaths, name: &str, at: &str) {
    let current = JsonObject::from([
        ("name", JsonValue::from(name)),
        ("updated_at", JsonValue::from(at)),
    ]);
    std::fs::write(
        &paths.current_file,
        canonical_bytes(&JsonValue::Object(current)).unwrap(),
    )
    .unwrap();
}

/// Write journal rows as canonical lines, exactly as `journal.append` does.
pub fn write_journal(root: &Path, rows: &[JsonValue]) {
    let mut text = String::new();
    for row in rows {
        text.push_str(&checkpoint_format::canonicalize(row).unwrap());
        text.push('\n');
    }
    std::fs::write(root.join("journal.jsonl"), text).unwrap();
}

/// Append RAW bytes to the journal (the only way to tear a line).
pub fn append_journal_raw(root: &Path, raw: &str) {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(root.join("journal.jsonl"))
        .unwrap();
    file.write_all(raw.as_bytes()).unwrap();
}

/// A journal command row in the shape store commands append.
pub fn journal_row(
    seq: i64,
    ts: &str,
    kind: &str,
    command: Option<&str>,
    summary: &str,
    inverse: JsonValue,
    forward: JsonValue,
) -> JsonValue {
    let mut row = JsonObject::from([
        ("seq", JsonValue::Int(seq)),
        ("ts", JsonValue::from(ts)),
        ("kind", JsonValue::from(kind)),
        ("summary", JsonValue::from(summary)),
        ("inverse", inverse),
        ("forward", forward),
    ]);
    if let Some(command) = command {
        row.set("command", JsonValue::from(command));
    }
    JsonValue::Object(row)
}

/// A heads-snapshot value (`{heads: {name: {checkpoint_id} | null}}`), the
/// shape undo/redo inverses carry — the full head object, as the store
/// snapshots it, or null for a name that did not exist.
pub fn heads_snapshot(pairs: &[(&str, Option<&str>)]) -> JsonValue {
    let heads: JsonObject = pairs
        .iter()
        .map(|(name, id)| {
            (
                name.to_string(),
                id.map(|id| {
                    JsonValue::Object(JsonObject::from([("checkpoint_id", JsonValue::from(id))]))
                })
                .unwrap_or(JsonValue::Null),
            )
        })
        .collect();
    JsonValue::Object(JsonObject::from([("heads", JsonValue::Object(heads))]))
}

/// Store a blob, returning its hash (`BlobStore.putBytes`).
pub fn write_blob(paths: &StorePaths, bytes: &[u8]) -> String {
    let hash = checkpoint_format::sha256_hex(bytes);
    let shard = paths.objects_dir.join(&hash[..2]);
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join(&hash), bytes).unwrap();
    hash
}

/// Write a lane manifest blob and return the record's lane
/// entry `{codec_version, manifest_hash}`.
pub fn write_manifest(
    paths: &StorePaths,
    lane: &str,
    codec_version: i64,
    payload: JsonValue,
) -> JsonValue {
    let manifest = JsonObject::from([
        ("lane", JsonValue::from(lane)),
        ("codec_version", JsonValue::Int(codec_version)),
        ("payload", payload),
    ]);
    let hash = write_blob(
        paths,
        &canonical_bytes(&JsonValue::Object(manifest)).unwrap(),
    );
    JsonValue::Object(JsonObject::from([
        ("codec_version", JsonValue::Int(codec_version)),
        ("manifest_hash", JsonValue::from(hash.as_str())),
    ]))
}

/// A valid v1 files-lane payload (`entries` + capture-time ignore set).
pub fn files_payload(entries: &[(&str, &str)]) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        (
            "entries",
            JsonValue::Array(
                entries
                    .iter()
                    .map(|(path, hash)| {
                        JsonValue::Object(JsonObject::from([
                            ("path", JsonValue::from(*path)),
                            ("kind", JsonValue::from("file")),
                            ("hash", JsonValue::from(*hash)),
                            ("bytes", JsonValue::Int(1)),
                        ]))
                    })
                    .collect(),
            ),
        ),
        (
            "ignore",
            JsonValue::Object(JsonObject::from([(
                "patterns",
                JsonValue::Array(vec![JsonValue::from("target/")]),
            )])),
        ),
    ]))
}

/// ICU-root `localeCompare` over the head-name alphabet — an INDEPENDENT
/// copy of the crate-private `text::locale_compare_ascii`, kept here so the
/// oracle collation battery survives the public-API shrink (two
/// implementations agreeing with node is a stronger pin than one).
#[allow(dead_code)] // only the oracle binary sorts with it
pub fn locale_compare_ascii(a: &str, b: &str) -> std::cmp::Ordering {
    fn primary(c: char) -> u32 {
        match c {
            '_' => 0,
            '-' => 1,
            '.' => 2,
            '/' => 3,
            '0'..='9' => 4 + c as u32 - '0' as u32,
            'a'..='z' => 14 + c as u32 - 'a' as u32,
            'A'..='Z' => 14 + c as u32 - 'A' as u32,
            _ if c.is_ascii() => 0x100 + c as u32,
            _ => 0x1_0000 + c as u32,
        }
    }
    fn tertiary(c: char) -> u32 {
        match c {
            'a'..='z' => 2,
            'A'..='Z' => 8,
            _ => 2,
        }
    }
    let pa: Vec<u32> = a.chars().map(primary).collect();
    let pb: Vec<u32> = b.chars().map(primary).collect();
    match pa.cmp(&pb) {
        std::cmp::Ordering::Equal => {}
        order => return order,
    }
    let ta: Vec<u32> = a.chars().map(tertiary).collect();
    let tb: Vec<u32> = b.chars().map(tertiary).collect();
    ta.cmp(&tb)
}
