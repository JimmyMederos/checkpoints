//! The executable JS-opens-Rust cross-open leg (`GATE2-INTERFACES.md`
//! §"Conformance mechanics for Gate 2": cross-language Gate-2 legs follow the
//! certification_leg patterns).
//!
//! A disposable store is written ENTIRELY by the Rust `checkpoint-store`
//! crate — `init_store`, `publish_bytes`, then `save_prefix` (manifests →
//! record, the Gate-2 prefix) over seeded inputs — after which the FROZEN
//! JavaScript engine is driven through `gen/open-rust-store.mjs` to open and
//! verify it read-only. The leg asserts `opened:true`, verdict `intact`,
//! verified config stamp, and that the single record's id/integrity match
//! exactly what `checkpoint-store` reported from its own receipts.
//!
//! Runs in normal `cargo test`; if node itself is unavailable the leg skips
//! LOUDLY on stderr (an unavailable oracle must never look green silently).

use std::path::Path;
use std::process::Command;

use checkpoint_conformance::tempdir::TempDir;
use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_store::{init_store, save_prefix, SaveArgs};

fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

fn field_str<'a>(value: &'a JsonValue, key: &str) -> Option<&'a str> {
    field(value, key).and_then(JsonValue::as_str)
}

#[test]
fn js_opens_and_verifies_a_rust_written_store() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));

    let node_version = match Command::new("node").arg("--version").output() {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }
        _ => {
            eprintln!(
                "SKIPPED LOUDLY: node is unavailable — the JS-opens-Rust cross-open leg \
                 (gen/open-rust-store.mjs) did NOT run; this is NOT a green result"
            );
            return;
        }
    };
    eprintln!("cross-open: node {node_version}");

    // ---- the Rust writer journey (seeded, deterministic) --------------------
    let work = TempDir::new("ckpt-cross-open").expect("scratch dir");
    let store_root = work.path().join("store");
    let project_id = "conformance/project";
    let root_id = "conformance/root";
    const EPOCH_MS: u64 = 1_767_571_200_000; // 2026-01-05T00:00:00.000Z

    let initialized = init_store(&store_root, project_id, root_id, || EPOCH_MS).expect("init");
    let publisher = initialized.store.publisher();

    // Seeded content blobs (the same journey the writer-basics arms drive).
    const SEEDS: [(&str, &str, u32); 2] = [
        ("bin/run.sh", "#!/bin/sh\necho writer-basics\n", 0o755),
        ("hello.txt", "hello, writer journey\n", 0o644),
    ];
    let mut rows: Vec<(&str, String, i64, i64)> = Vec::new();
    for (path, text, mode) in SEEDS.iter() {
        let receipt = publisher
            .publish_bytes("blob", text.as_bytes())
            .expect("publish blob");
        rows.push((
            path,
            receipt.hash.as_str().to_string(),
            receipt.size as i64,
            *mode as i64,
        ));
    }
    let entries: Vec<JsonValue> = rows
        .iter()
        .map(|(path, hash, size, mode)| {
            JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(*path)),
                ("kind", JsonValue::from("file")),
                ("size", JsonValue::Int(*size)),
                ("hash", JsonValue::from(hash.as_str())),
                ("mode", JsonValue::Int(*mode)),
            ]))
        })
        .collect();
    let captured_at = checkpoint_store::iso_ms_utc(EPOCH_MS as i64);
    let payload = JsonObject::from([
        (
            "root_id",
            JsonValue::from("conformance-files-root/writer-basics"),
        ),
        ("captured_at", JsonValue::from(captured_at.as_str())),
        (
            "ignore",
            JsonValue::Object(JsonObject::from([
                ("source", JsonValue::Null),
                ("patterns", JsonValue::Array(Vec::new())),
            ])),
        ),
        ("entries", JsonValue::Array(entries)),
        ("skipped", JsonValue::Array(Vec::new())),
    ]);
    let ts = captured_at.clone();
    let saved = save_prefix(
        publisher,
        project_id,
        root_id,
        &SaveArgs::new(vec![("files".to_string(), JsonValue::Object(payload))], &ts),
    )
    .expect("save prefix");
    let expected_record_id = saved.record.id().as_str().to_string();
    let expected_record_integrity = saved
        .record
        .value()
        .get("integrity")
        .and_then(JsonValue::as_str)
        .expect("record.integrity")
        .to_string();
    let expected_config_integrity = initialized
        .store
        .config()
        .integrity()
        .expect("stamped config carries integrity")
        .to_string();

    // ---- the leg: the frozen engine opens the Rust-written store ------------
    let output = Command::new("node")
        .arg(manifest_dir.join("gen/open-rust-store.mjs"))
        .arg(&store_root)
        .output()
        .expect("spawn node gen/open-rust-store.mjs");
    assert!(
        output.status.success(),
        "open-rust-store.mjs exited {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
    let line = stdout.trim().lines().next_back().expect("one summary line");
    let summary = checkpoint_format::parse_json(line).expect("summary line parses");

    assert_eq!(
        field(&summary, "opened").and_then(JsonValue::as_bool),
        Some(true),
        "the frozen JS engine must OPEN the Rust-written store: {line}"
    );
    assert_eq!(
        field_str(&summary, "verdict"),
        Some("intact"),
        "the frozen JS engine must verify it intact"
    );
    assert_eq!(
        field(&summary, "config_integrity_verified").and_then(JsonValue::as_bool),
        Some(true),
        "JS recomputes hashCanonical(config − integrity) and must confirm the Rust stamp"
    );
    assert_eq!(
        field_str(&summary, "config_integrity"),
        Some(expected_config_integrity.as_str()),
        "config integrity must match what checkpoint-store wrote"
    );
    assert_eq!(
        field(&summary, "record_count").and_then(JsonValue::as_int),
        Some(1),
        "exactly the one save-prefix record"
    );
    let records = field(&summary, "records")
        .and_then(JsonValue::as_array)
        .expect("records array");
    assert_eq!(records.len(), 1);
    assert_eq!(
        field_str(&records[0], "id"),
        Some(expected_record_id.as_str()),
        "record id must match checkpoint-store's receipt"
    );
    assert_eq!(
        field_str(&records[0], "integrity"),
        Some(expected_record_integrity.as_str()),
        "record integrity must match checkpoint-store's receipt"
    );
    assert_eq!(
        field(&records[0], "integrity_verified").and_then(JsonValue::as_bool),
        Some(true),
        "JS verifyRecord must pass the Rust-minted record"
    );
    let blobs = field(&summary, "blobs_verified")
        .and_then(JsonValue::as_object)
        .expect("blobs_verified object");
    // 2 seeded content blobs + 1 published lane-manifest blob = 3 CAS objects.
    assert_eq!(blobs.get("total"), Some(&JsonValue::Int(3)));
    assert_eq!(blobs.get("matched"), Some(&JsonValue::Int(3)));
    assert_eq!(blobs.get("mismatched"), Some(&JsonValue::Int(0)));

    eprintln!(
        "cross-open: PASS — the frozen JS engine opened and verified the Rust-written store intact \
         (config stamp + record {expected_record_id} + 3 blobs)"
    );
}
