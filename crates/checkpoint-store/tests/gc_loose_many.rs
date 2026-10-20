//! GC over thousands of LOOSE objects (1.x stores, and 2.x objects at or
//! over the pack limit): the plan and the sweep must not hold one open file
//! per candidate. Default soft descriptor limits are 256-1024, so a few
//! thousand candidates used to refuse with EMFILE.

#[allow(dead_code)]
#[path = "gc/support.rs"]
mod support;

use std::path::Path;

use checkpoint_format::{sha256_hex, JsonValue};
use checkpoint_store::{garbage_collect, GcRequest};

const NOW: &str = "4102444800000";
const BLOBS: usize = 1600;
const RECORDS: usize = 1300;

fn gc(root: &Path, consented: bool) -> checkpoint_store::GcOutcome {
    support::with_clock(NOW, || {
        garbage_collect(GcRequest {
            root: root.to_path_buf(),
            consented,
            project_id: None,
        })
    })
    .unwrap()
}

fn count(payload: &checkpoint_format::JsonObject, key: &str) -> usize {
    match payload.get(key) {
        Some(JsonValue::Array(rows)) => rows.len(),
        _ => panic!("{key} is not an array"),
    }
}

fn loose_files(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|shard| shard.file_name() != "pack")
        .map(|shard| std::fs::read_dir(shard.path()).unwrap().count())
        .sum()
}

#[test]
fn thousands_of_loose_candidates_neither_exhaust_descriptors_nor_survive_a_sweep() {
    let root = support::fixture();
    let blobs_before = loose_files(&root.join("objects"));
    let records_before = loose_files(&root.join("records"));
    for i in 0..BLOBS {
        let bytes = format!("loose orphan blob {i}\n").into_bytes();
        let hash = sha256_hex(&bytes);
        let dir = root.join("objects").join(&hash[..2]);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(&hash), bytes).unwrap();
    }
    for i in 0..RECORDS {
        let id = sha256_hex(format!("loose orphan record {i}").as_bytes());
        let dir = root.join("records").join(&id[..2]);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{id}.json")), b"orphan record\n").unwrap();
    }

    let preview = gc(&root, false);
    assert_eq!(count(&preview.payload, "collectable"), BLOBS + RECORDS);

    let swept = gc(&root, true);
    assert_eq!(count(&swept.payload, "collectable"), BLOBS + RECORDS);
    assert_eq!(loose_files(&root.join("objects")), blobs_before);
    assert_eq!(loose_files(&root.join("records")), records_before);
    std::fs::remove_dir_all(root).unwrap();
}
