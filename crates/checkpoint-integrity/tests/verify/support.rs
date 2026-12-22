//! Hostile and doctrine-regression tests for `verify`, over writable
//! tempdir LOOKALIKES of the conformance fixtures (the corpus itself is
//! never written — always copied first).

use std::path::{Path, PathBuf};

use checkpoint_format::records::{compute_id, compute_integrity};
use checkpoint_format::{JsonObject, JsonValue};

pub(super) fn corpus_fixtures() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("checkpoint-conformance")
        .join("fixtures");
    assert!(
        dir.is_dir(),
        "checkpoint-conformance fixtures dir not found next to the workspace: {}",
        dir.display()
    );
    dir
}

pub(super) fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("mkdir");
    for entry in std::fs::read_dir(from).expect("readdir") {
        let entry = entry.expect("entry");
        let dest = to.join(entry.file_name());
        if entry.file_type().expect("file_type").is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), &dest).expect("copy");
        }
    }
}

/// A copy of a corpus store at `<dir>/store`; `<dir>` goes when it drops.
pub(super) struct StoreCopy {
    store: PathBuf,
    _dir: checkpoint_testdir::TestDir,
}

impl std::ops::Deref for StoreCopy {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.store
    }
}

impl AsRef<Path> for StoreCopy {
    fn as_ref(&self) -> &Path {
        &self.store
    }
}

pub(super) fn fixture_copy(fixture: &str, tag: &str) -> StoreCopy {
    let fixtures = corpus_fixtures();
    let dir = std::env::temp_dir().join(format!(
        "checkpoint-integrity-test-{}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let guard = checkpoint_testdir::TestDir::adopt(dir.clone());
    let dest = dir.join("store");
    copy_dir(&fixtures.join(fixture), &dest);
    StoreCopy {
        store: dest,
        _dir: guard,
    }
}

/// Leave no live root: no head, no current head, no journal. Records stay,
/// but nothing the collector would keep reaches them, so an object only they
/// name is genuinely retirable. (A receipt alone never retires an object that
/// a head still reaches; `a_live_record_outranks_the_receipts` pins that.)
pub(super) fn drop_every_live_root(store_root: &Path) {
    for entry in std::fs::read_dir(store_root.join("heads")).expect("heads") {
        std::fs::remove_file(entry.expect("head").path()).expect("remove head");
    }
    let _ = std::fs::remove_file(store_root.join("current-head.json"));
    let _ = std::fs::remove_file(store_root.join("journal.jsonl"));
}

pub(super) fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

pub(super) fn state_of(verdict: &JsonValue) -> &str {
    field(verdict, "state")
        .and_then(JsonValue::as_str)
        .expect("state")
}

pub(super) fn findings(verdict: &JsonValue) -> &[JsonValue] {
    field(verdict, "findings")
        .and_then(JsonValue::as_array)
        .expect("findings")
}

/// The first CONTENT blob in the store (name = hash), for damage tests.
/// Never the lane manifest: readdir order is the filesystem's choice, and a
/// pick that lands on the manifest breaks the manifest-decode leg instead,
/// masking the row under test (observed: the same fixture copies in a
/// different readdir order on /tmp and this test picked the manifest).
pub(super) fn first_blob(store_root: &Path) -> (String, PathBuf) {
    let (_manifest_hash, manifest_path) = manifest_blob(store_root);
    let objects = store_root.join("objects");
    for shard in std::fs::read_dir(&objects).expect("objects") {
        let shard = shard.expect("shard").file_name();
        if shard.to_string_lossy().len() != 2 {
            continue;
        }
        let shard_dir = objects.join(&shard);
        for entry in std::fs::read_dir(&shard_dir).expect("shard dir") {
            let name = entry.expect("blob").file_name();
            if name.to_string_lossy().len() != 64 {
                continue;
            }
            let path = shard_dir.join(&name);
            if path != manifest_path {
                return (name.to_string_lossy().into_owned(), path);
            }
        }
    }
    panic!("a content blob")
}

pub(super) fn manifest_blob(store_root: &Path) -> (String, PathBuf) {
    let head_text =
        std::fs::read_to_string(store_root.join("heads").join("main.json")).expect("head");
    let head = checkpoint_format::parse_json(&head_text).expect("head parses");
    let id = field(&head, "checkpoint_id")
        .and_then(JsonValue::as_str)
        .expect("checkpoint_id");
    let record_text = std::fs::read_to_string(
        store_root
            .join("records")
            .join(&id[..2])
            .join(format!("{id}.json")),
    )
    .expect("record");
    let record = checkpoint_format::parse_json(&record_text).expect("record parses");
    let hash = field(&record, "lanes")
        .and_then(|lanes| field(lanes, "files"))
        .and_then(|files| field(files, "manifest_hash"))
        .and_then(JsonValue::as_str)
        .expect("files lane manifest_hash")
        .to_string();
    let path = store_root.join("objects").join(&hash[..2]).join(&hash);
    (hash, path)
}

/// The tip's record id and its parent's, from the fixture's own files.
pub(super) fn tip_and_parent(store_root: &Path) -> (String, String) {
    let head = std::fs::read_to_string(store_root.join("heads").join("main.json")).expect("head");
    let head = checkpoint_format::parse_json(&head).expect("head json");
    let tip = field(&head, "checkpoint_id")
        .and_then(JsonValue::as_str)
        .expect("tip")
        .to_string();
    let record = std::fs::read_to_string(
        store_root
            .join("records")
            .join(&tip[..2])
            .join(format!("{tip}.json")),
    )
    .expect("tip record");
    let record = checkpoint_format::parse_json(&record).expect("record json");
    let parent = field(&record, "parents")
        .and_then(JsonValue::as_array)
        .and_then(|parents| parents.first())
        .and_then(JsonValue::as_str)
        .expect("the fixture's tip has a parent")
        .to_string();
    (tip, parent)
}

/// Give `main` a new tip: its present one with a `lane` whose manifest holds
/// `payload`. Every id and hash in it is right.
pub(super) fn add_lane_to_tip(store_root: &Path, lane: &str, payload: &str) {
    set_lane_of_tip(store_root, lane, 1, payload);
}

pub(super) fn set_lane_of_tip(store_root: &Path, lane: &str, codec: i64, payload: &str) {
    let write = |path: PathBuf, text: &str| {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    };
    let read = |path: &Path| {
        let text = std::fs::read_to_string(path).expect("read");
        let value = checkpoint_format::parse_json(&text).expect("parses");
        value.as_object().expect("object").clone()
    };
    let record_path = |id: &str| {
        store_root
            .join("records")
            .join(&id[..2])
            .join(format!("{id}.json"))
    };
    let canonical = |object: &JsonObject| {
        checkpoint_format::canonicalize(&JsonValue::Object(object.clone())).expect("canonical")
    };

    let manifest = format!(r#"{{"codec_version":{codec},"lane":"{lane}","payload":{payload}}}"#);
    let hash = checkpoint_format::sha256_hex(manifest.as_bytes());
    write(
        store_root.join("objects").join(&hash[..2]).join(&hash),
        &manifest,
    );

    let head_path = store_root.join("heads").join("main.json");
    let mut head = read(&head_path);
    let tip = head.get("checkpoint_id").and_then(JsonValue::as_str);
    let mut record = read(&record_path(tip.expect("tip")));
    let mut lanes = record
        .get("lanes")
        .and_then(JsonValue::as_object)
        .expect("lanes")
        .clone();
    let entry = JsonObject::from([
        ("codec_version", JsonValue::Int(codec)),
        ("manifest_hash", JsonValue::from(hash.as_str())),
    ]);
    lanes.set(lane, JsonValue::Object(entry));
    record.set("lanes", JsonValue::Object(lanes));
    let id = compute_id(&record).expect("id").to_string();
    record.set("id", JsonValue::from(id.as_str()));
    record.set("short_serial", JsonValue::from(&id[..8]));
    let integrity = compute_integrity(&record).expect("integrity").to_string();
    record.set("integrity", JsonValue::from(integrity.as_str()));
    write(record_path(&id), &canonical(&record));
    head.set("checkpoint_id", JsonValue::from(id.as_str()));
    write(head_path, &canonical(&head));
}

/// Store `bytes`; returns their id.
pub(super) fn put(store_root: &Path, bytes: &[u8]) -> String {
    let hash = checkpoint_format::sha256_hex(bytes);
    let path = object_path(store_root, &hash);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, bytes).expect("write");
    hash
}

pub(super) fn object_path(store_root: &Path, id: &str) -> PathBuf {
    store_root.join("objects").join(&id[..2]).join(id)
}

/// Give `main` a new tip with `n` files, whose list is stored in parts.
/// Returns the ids of the parts.
pub(super) fn tip_with_list_in_parts(store_root: &Path, n: usize) -> Vec<String> {
    let rows: Vec<JsonValue> = (0..n)
        .map(|at| {
            let content = format!("content {at}");
            JsonValue::Object(JsonObject::from([
                ("hash", JsonValue::from(put(store_root, content.as_bytes()))),
                ("kind", JsonValue::from("file")),
                ("mode", JsonValue::Int(0o644)),
                ("path", JsonValue::from(format!("dir/{at:04}"))),
                ("size", JsonValue::Int(content.len() as i64)),
            ]))
        })
        .collect();
    let mut parts = Vec::new();
    let (key, rows) = checkpoint_format::files_list::write_list(&rows, &mut |bytes| {
        parts.push(put(store_root, bytes));
        checkpoint_format::ContentHash::new(checkpoint_format::sha256_hex(bytes))
    })
    .expect("list");
    let rows = checkpoint_format::canonicalize(&rows).expect("canonical");
    let payload = format!(r#"{{"ignore":{{"patterns":[]}},"{key}":{rows}}}"#);
    set_lane_of_tip(store_root, "files", 2, &payload);
    parts
}
