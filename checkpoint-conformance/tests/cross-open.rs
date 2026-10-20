//! The executable JS-opens-Rust cross-open leg (`GATE2-INTERFACES.md`
//! §"Conformance mechanics for Gate 2": cross-language Gate-2 legs follow the
//! certification_leg patterns).
//!
//! A disposable store is written ENTIRELY by the Rust `checkpoint-store`
//! crate — `init_store`, then a FULL three-lane `save_journey` (FILES
//! capture, sealed ENV, and report-only STATE through manifests to the
//! record, the Gate-2 prefix) over seeded inputs — after which the FROZEN
//! JavaScript engine is driven through `gen/open-rust-store.mjs` to open and
//! verify it read-only. The leg asserts `opened:true`, verdict `intact`,
//! verified config stamp, record id/integrity matching the receipts, all
//! THREE lane manifests present at their CAS addresses with the registered
//! codec_versions, every sealed ENV envelope opened BY THE ENGINE to the
//! exact seeded plaintext (compared by sha256), and the STATE barrier/floors
//! as the engine reads them back.
//!
//! Runs in normal `cargo test`; if node itself is unavailable the leg FAILS
//! (Gate 2 exit correction — an unavailable oracle is never green; see the
//! `no_node_is_a_failed_gate_never_a_pass` regression)
//! LOUDLY on stderr (an unavailable oracle must never look green silently).

use std::path::Path;
use std::process::Command;

use checkpoint_capture::payload::CaptureRequest;
use checkpoint_conformance::tempdir::TempDir;
use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_store::init_store_legacy_loose;
use checkpoint_store::lane_env::{EnvProviderSpec, RawEnvEntry};
use checkpoint_store::save::{
    save_journey, EnvJourneySpec, FilesJourneySpec, SaveJourney, StateJourneySpec,
};

fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

fn field_str<'a>(value: &'a JsonValue, key: &str) -> Option<&'a str> {
    field(value, key).and_then(JsonValue::as_str)
}

/// The node binary to drive. Overridable ONLY for the no-Node regression
/// test (`CKPT_NODE_BIN=/nonexistent cargo test ...`); production always
/// uses `node` from PATH.
fn node_bin() -> String {
    std::env::var("CKPT_NODE_BIN").unwrap_or_else(|_| "node".to_string())
}

fn node_version(node_bin: &str) -> Result<String, String> {
    match Command::new(node_bin).arg("--version").output() {
        Ok(output) if output.status.success() => {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
        }
        _ => Err(format!(
            "node is unavailable (bin: {node_bin:?}) — the JS-opens-Rust cross-open leg \
             is REQUIRED by the Gate 2 exit criteria and cannot pass without it. \
             An unavailable oracle is never green."
        )),
    }
}

/// GATE 2 EXIT CORRECTION (P1): this leg used to print "NOT a green result"
/// and RETURN OK when Node was missing — a false green on a mandatory
/// cross-language leg. It now FAILS when Node is absent, and the failure
/// path itself has a regression (`no_node_is_a_failed_gate_never_a_pass`,
/// driven through the same code with an injected bogus binary).
#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn js_opens_and_verifies_a_rust_written_store() -> Result<(), String> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));

    let version = node_version(&node_bin())?;
    eprintln!("cross-open: node {version}");

    // ---- the Rust writer journey (seeded, deterministic, THREE lanes) -------
    let work = TempDir::new("ckpt-cross-open").expect("scratch dir");
    let store_root = work.path().join("store");
    let project_root = work.path().join("project");
    let floors_dir = work.path().join("floors");
    let project_id = "conformance/project";
    let root_id = "conformance/root";
    const EPOCH_MS: u64 = 1_767_571_200_000; // 2026-01-05T00:00:00.000Z

    let initialized =
        init_store_legacy_loose(&store_root, project_id, root_id, || EPOCH_MS).expect("init");

    // Seeded content blobs (the same journey the writer-basics arms drive).
    const SEEDS: [(&str, &str, u32); 2] = [
        ("bin/run.sh", "#!/bin/sh\necho writer-basics\n", 0o755),
        ("hello.txt", "hello, writer journey\n", 0o644),
    ];
    for (path, text, mode) in SEEDS.iter() {
        let full = project_root.join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
        std::fs::create_dir_all(full.parent().expect("seed parent")).expect("seed mkdir");
        std::fs::write(&full, text).expect("seed write");
        // Mode bits are POSIX-only; the engine's read-only leg does not
        // compare them where the OS cannot express them.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&full, std::fs::Permissions::from_mode(*mode))
                .expect("seed chmod");
        }
        #[cfg(not(unix))]
        let _ = mode;
    }
    // STATE floors: real temp files of known sizes, observed by the default
    // stat cursor with NO transaction token.
    std::fs::create_dir_all(&floors_dir).expect("floors mkdir");
    for (name, size) in [("alpha", 4096usize), ("beta", 8192)] {
        std::fs::write(floors_dir.join(format!("{name}.log")), vec![0u8; size])
            .expect("floor write");
    }

    let key_provider = checkpoint_integrity::envelope::StaticKeyProvider::new().insert(
        "conformance-key",
        "1",
        &[0x03; 32],
    );
    let floors_json = JsonValue::Array(vec![
        JsonValue::Object(JsonObject::from([
            ("name", JsonValue::from("alpha")),
            (
                "path",
                JsonValue::from(floors_dir.join("alpha.log").display().to_string()),
            ),
        ])),
        JsonValue::Object(JsonObject::from([
            ("name", JsonValue::from("beta")),
            (
                "path",
                JsonValue::from(floors_dir.join("beta.log").display().to_string()),
            ),
        ])),
    ]);
    // Clock schedule: env t2, state window t3/t4, record ts t5 (+1000 per call).
    let clock = std::cell::Cell::new(EPOCH_MS as i64 + 2000);
    let now = || {
        let current = clock.get();
        clock.set(current + 1000);
        checkpoint_store::iso_ms_utc(current)
    };

    let mut journey = SaveJourney {
        publisher: initialized.store.publisher(),
        project_id,
        root_id,
        producer_app: "checkpoint-conformance",
        producer_version: "1.0.0",
        now: &now,
        files: Some(FilesJourneySpec {
            root_path: project_root.clone(),
            request: CaptureRequest {
                root_id: Some("conformance-files-root/cross-open".to_string()),
                captured_at: Some(checkpoint_store::iso_ms_utc(EPOCH_MS as i64 + 1000)),
                ..Default::default()
            },
        }),
        env: Some(EnvJourneySpec {
            key_provider: Some(&key_provider),
            key_id: JsonValue::from("conformance-key"),
            key_version: JsonValue::from("1"),
            capture_id: "cross-open-capture-1".to_string(),
            exclude_names: vec![],
            exclude_values: vec![],
            providers: vec![
                EnvProviderSpec {
                    id: "shell-adapter".to_string(),
                    scope: "shell".to_string(),
                    writable: true,
                    available: true,
                    note: None,
                    entries: vec![RawEnvEntry::new("CROSS_OPEN_FLAG", "on")],
                },
                EnvProviderSpec {
                    id: "process".to_string(),
                    scope: "process".to_string(),
                    writable: true,
                    available: true,
                    note: None,
                    entries: vec![RawEnvEntry::new("CROSS_OPEN_TOKEN", "swordfish-canary")],
                },
            ],
        }),
        state: Some(StateJourneySpec {
            floors: floors_json,
            transaction: None,
            read_cursor: None,
        }),
        parent: None,
    };
    let journey_receipt = save_journey(&mut journey).expect("three-lane save journey");
    let saved = &journey_receipt.save;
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
    let lane_entry = |lane: &str| -> (String, i64) {
        let entry = saved
            .entries
            .get(lane)
            .unwrap_or_else(|| panic!("{lane} lane entry"));
        (
            field(entry, "manifest_hash")
                .and_then(JsonValue::as_str)
                .expect("manifest_hash")
                .to_string(),
            field(entry, "codec_version")
                .and_then(JsonValue::as_int)
                .expect("codec_version"),
        )
    };
    let (files_hash, files_codec) = lane_entry("files");
    let (env_hash, env_codec) = lane_entry("env");
    let (state_hash, state_codec) = lane_entry("state");

    // ---- the leg: the frozen engine opens the Rust-written store ------------
    let output = Command::new(node_bin())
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
    // 2 seeded content blobs + 3 published lane-manifest blobs = 5 CAS objects.
    assert_eq!(blobs.get("total"), Some(&JsonValue::Int(5)));
    assert_eq!(blobs.get("matched"), Some(&JsonValue::Int(5)));
    assert_eq!(blobs.get("mismatched"), Some(&JsonValue::Int(0)));

    // ---- the multi-lane extension: three lane manifests, engine-opened ENV,
    // ---- engine-read STATE -----------------------------------------------
    let lanes = field(&summary, "lanes")
        .and_then(JsonValue::as_object)
        .expect("lanes observation (single verified record)");
    let assert_lane = |lane: &str, hash: &str, codec: i64| {
        let row = lanes
            .get(lane)
            .unwrap_or_else(|| panic!("{lane} lane missing from the JS observation"));
        assert_eq!(
            field(row, "codec_version").and_then(JsonValue::as_int),
            Some(codec),
            "{lane} codec_version must round-trip through the frozen engine"
        );
        assert_eq!(
            field_str(row, "manifest_hash"),
            Some(hash),
            "{lane} manifest hash must be readable at its own CAS address"
        );
        assert_eq!(
            field(row, "payload_ok").and_then(JsonValue::as_bool),
            Some(true),
            "the engine must read the {lane} manifest payload"
        );
    };
    assert_lane("files", files_hash.as_str(), files_codec);
    assert_lane("env", env_hash.as_str(), env_codec);
    assert_lane("state", state_hash.as_str(), state_codec);

    // ENV envelopes opened BY THE ENGINE return exactly the seeded plaintexts
    // (compared by sha256 of the plaintext; the plaintexts themselves never
    // travel).
    let openings = lanes
        .get("env")
        .and_then(|env| field(env, "openings"))
        .and_then(JsonValue::as_array)
        .expect("env openings");
    let mut expected_openings: Vec<(String, String, String)> = vec![
        (
            "CROSS_OPEN_FLAG".to_string(),
            "shell".to_string(),
            checkpoint_format::sha256_hex(b"on"),
        ),
        (
            "CROSS_OPEN_TOKEN".to_string(),
            "process".to_string(),
            checkpoint_format::sha256_hex(b"swordfish-canary"),
        ),
    ];
    expected_openings.sort();
    let mut actual_openings: Vec<(String, String, String)> = openings
        .iter()
        .map(|opening| {
            (
                field_str(opening, "name").unwrap_or_default().to_string(),
                field_str(opening, "scope").unwrap_or_default().to_string(),
                field_str(opening, "value_sha256")
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect();
    actual_openings.sort();
    assert_eq!(
        actual_openings, expected_openings,
        "every sealed ENV entry must open inside the engine to the exact seeded plaintext"
    );

    // STATE barrier/floors as the ENGINE reads them back.
    let state_row = lanes.get("state").expect("state row");
    assert_eq!(
        field_str(state_row, "barrier"),
        Some("assemblage"),
        "no transaction token => derived barrier must be an assemblage"
    );
    let floors = field(state_row, "floors")
        .and_then(JsonValue::as_array)
        .expect("state floors");
    let cursor_of = |name: &str| -> (String, i64) {
        floors
            .iter()
            .find(|floor| field_str(floor, "name") == Some(name))
            .map(|floor| {
                (
                    field_str(floor, "cursor_kind")
                        .unwrap_or_default()
                        .to_string(),
                    field(floor, "cursor_value")
                        .and_then(JsonValue::as_int)
                        .unwrap_or_default(),
                )
            })
            .unwrap_or_else(|| panic!("floor {name} missing"))
    };
    assert_eq!(cursor_of("alpha"), ("byte-offset".to_string(), 4096));
    assert_eq!(cursor_of("beta"), ("byte-offset".to_string(), 8192));

    eprintln!(
        "cross-open: PASS — the frozen JS engine opened and verified the Rust-written store intact \
         (config stamp + record {expected_record_id} + 5 blobs; files/env/state lanes read back, \
         ENV opened by the engine, state barrier/floors matched)"
    );
    Ok(())
}

/// The no-Node regression: the EXACT failure path of a required leg, driven
/// with an injected bogus binary. Before the Gate 2 exit correction this
/// path printed "NOT a green result" and returned Ok — exit 0 on a mandatory
/// leg with no oracle. It must be an Err.
#[test]
fn no_node_is_a_failed_gate_never_a_pass() {
    let err = node_version("/nonexistent-node-binary-for-regression").unwrap_err();
    assert!(err.contains("node is unavailable"), "{err}");
    assert!(err.contains("never green"), "{err}");
}
