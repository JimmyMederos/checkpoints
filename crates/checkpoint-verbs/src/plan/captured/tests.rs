use std::path::Path;

use checkpoint_format::files_list::write_list;
use checkpoint_format::layout::layout;
use checkpoint_format::records::{compute_id, compute_integrity};
use checkpoint_format::{canonicalize, sha256_hex, ContentHash, JsonObject, JsonValue};
use checkpoint_reconcile::announce::CapturedPaths;

use super::captured_store_paths;

fn put(store: &Path, bytes: &[u8]) -> ContentHash {
    let hash = sha256_hex(bytes);
    let dir = store.join("objects").join(&hash[..2]);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(&hash), bytes).unwrap();
    ContentHash::new(hash).unwrap()
}

/// A checkpoint of `n` files whose list is stored in parts; returns their ids.
fn checkpoint(store: &Path, prefix: &str, n: usize) -> Vec<ContentHash> {
    let rows: Vec<JsonValue> = (0..n)
        .map(|at| {
            JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(format!("{prefix}{at:04}"))),
                ("kind", JsonValue::from("link")),
                ("target", JsonValue::from("t")),
            ]))
        })
        .collect();
    let mut parts = Vec::new();
    let (key, rows) = write_list(&rows, &mut |bytes| {
        parts.push(put(store, bytes));
        Ok(put(store, bytes))
    })
    .unwrap();
    let rows = canonicalize(&rows).unwrap();
    let manifest = format!(
        r#"{{"codec_version":2,"lane":"files","payload":{{"ignore":{{"patterns":[]}},"{key}":{rows}}}}}"#
    );
    let lane = JsonObject::from([
        ("codec_version", JsonValue::Int(2)),
        (
            "manifest_hash",
            JsonValue::from(put(store, manifest.as_bytes()).as_str()),
        ),
    ]);
    let mut record = JsonObject::from([
        ("schema_version", JsonValue::from("1.0")),
        ("ts", JsonValue::from("2026-08-01T00:00:00.000Z")),
        ("parents", JsonValue::Array(Vec::new())),
        (
            "lanes",
            JsonValue::Object(JsonObject::from([("files", JsonValue::Object(lane))])),
        ),
    ]);
    let id = compute_id(&record).unwrap().to_string();
    record.set("id", JsonValue::from(id.as_str()));
    record.set("short_serial", JsonValue::from(&id[..8]));
    let integrity = compute_integrity(&record).unwrap().to_string();
    record.set("integrity", JsonValue::from(integrity.as_str()));
    let dir = store.join("records").join(&id[..2]);
    std::fs::create_dir_all(&dir).unwrap();
    let text = canonicalize(&JsonValue::Object(record)).unwrap();
    std::fs::write(dir.join(format!("{id}.json")), text).unwrap();
    parts
}

#[test]
fn lists_in_parts_give_every_path_or_none_at_all() {
    let dir = std::env::temp_dir().join(format!("ckpt-captured-parts-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = checkpoint_testdir::TestDir::adopt(dir);
    let paths = layout(&dir);
    let parts = checkpoint(&dir, "a/", 400);
    checkpoint(&dir, "a/", 401);
    checkpoint(&dir, "b/", 5);
    let CapturedPaths::Enumerated(found) = captured_store_paths(&paths).unwrap() else {
        panic!("enumerated");
    };
    assert_eq!(found.len(), 401 + 5);
    assert!(found.contains("a/0400") && found.contains("b/0004"));

    let part = parts[3].as_str();
    std::fs::remove_file(paths.objects_dir.join(&part[..2]).join(part)).unwrap();
    let CapturedPaths::CannotTell { reason } = captured_store_paths(&paths).unwrap() else {
        panic!("a lost part must not read as paths no checkpoint has");
    };
    assert!(reason.starts_with("cas/missing-object: "), "{reason}");
    assert!(reason.contains("the files from \"a/"), "{reason}");
}
