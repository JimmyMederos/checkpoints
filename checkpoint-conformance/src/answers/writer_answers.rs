//! Writer conformance journeys.

use std::path::Path;

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_store::{init_store_legacy_loose, save_prefix, SaveArgs};

use super::semantics::field;
use super::Produced;
use crate::expected::ExpectedDoc;

/// Seeded writer-basics content, exactly mirroring the generator.
const WRITER_SEEDS: [(&str, &str, u32); 2] = [
    ("bin/run.sh", "#!/bin/sh\necho writer-basics\n", 0o755),
    ("hello.txt", "hello, writer journey\n", 0o644),
];

/// Everything one full writer journey produced, plus the facts its arms need.
pub(super) struct WriterJourney {
    root: std::path::PathBuf,
    /// `(path, hash, size)` per seeded blob, localeCompare-sorted by path.
    blobs: Vec<(String, String, u64)>,
    manifest_hash: String,
    codec_version: i64,
    entry_count: usize,
    record_id: String,
    record_serial: String,
    record_integrity: String,
}

/// Drive the whole save prefix over the fixture's pinned inputs into a
/// disposable temp store. Panics are infrastructure failures (a broken crate),
/// not answer mismatches — those flow through the comparator as verdicts.
pub(super) fn run_writer_journey(expected: &ExpectedDoc, work: &Path) -> WriterJourney {
    let root = work.join("writer-journey");
    let project_id = expected
        .constant_str("project_id")
        .expect("constants.project_id");
    let root_id = expected.constant_str("root_id").expect("constants.root_id");
    let files_root_id = expected
        .constant_str("files_root_id")
        .expect("writer-basics carries constants.files_root_id");
    let epoch_ms: i64 = expected
        .constant_str("epoch_ms")
        .expect("expected doc carries constants.epoch_ms")
        .parse()
        .expect("epoch_ms is an integer");
    let producer = expected
        .constant("producer")
        .expect("constants.producer")
        .clone();
    let producer_app = field(&producer, "app")
        .and_then(JsonValue::as_str)
        .expect("producer.app")
        .to_string();
    let producer_version = field(&producer, "version")
        .and_then(JsonValue::as_str)
        .expect("producer.version")
        .to_string();

    // INIT — disposable store bootstrap (idempotent openStore analog). Each
    // answer arm runs its own journey, so any previous scratch store in this
    // per-key slot is swept first.
    let _ = std::fs::remove_dir_all(&root);
    let outcome = init_store_legacy_loose(&root, &project_id, &root_id, || epoch_ms as u64)
        .expect("writer journey: init_store");
    debug_assert!(
        outcome.created,
        "writer journey: the scratch store must be fresh"
    );

    // OBJECTS — BlobStore.putBytes over the seeded contents.
    let publisher = outcome.store.publisher();
    let mut blobs: Vec<(String, String, u64)> = Vec::new();
    for (path, text, _mode) in WRITER_SEEDS.iter() {
        let bytes = text.as_bytes();
        let receipt = publisher
            .publish_bytes("blob", bytes)
            .expect("writer journey: publish_bytes");
        blobs.push((
            path.to_string(),
            receipt.hash.as_str().to_string(),
            receipt.size,
        ));
    }

    // MANIFEST + RECORD — the save prefix over a hand-built files payload of
    // exactly the entries the original mint built (whole-root capture, empty ignore
    // set, mode recorded off-win32 masked).
    let captured_at = checkpoint_store::iso_ms_utc(epoch_ms);
    let ts = captured_at.clone();
    let mut entries = Vec::new();
    for (path, hash, size) in &blobs {
        let mode = WRITER_SEEDS
            .iter()
            .find(|(seed_path, _, _)| seed_path == path)
            .map(|(_, _, m)| *m as i64)
            .expect("seed row");
        entries.push(JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(path.as_str())),
            ("kind", JsonValue::from("file")),
            ("size", JsonValue::Int(*size as i64)),
            ("hash", JsonValue::from(hash.as_str())),
            ("mode", JsonValue::Int(mode)),
        ])));
    }
    let payload = JsonObject::from([
        ("root_id", JsonValue::from(files_root_id.as_str())),
        ("captured_at", JsonValue::from(captured_at.as_str())),
        (
            "ignore",
            JsonValue::Object(JsonObject::from([
                ("source", JsonValue::Null),
                ("patterns", JsonValue::Array(Vec::new())),
            ])),
        ),
        ("entries", JsonValue::Array(entries.clone())),
        ("skipped", JsonValue::Array(Vec::new())),
    ]);
    let args = SaveArgs {
        producer_app: &producer_app,
        producer_version: &producer_version,
        ..SaveArgs::new(vec![("files".to_string(), JsonValue::Object(payload))], &ts)
    };
    let checkpoint_store::SaveReceipt {
        record,
        entries: lane_entries,
        ..
    } = save_prefix(publisher, &project_id, &root_id, &args).expect("writer journey: save_prefix");

    let files_entry = lane_entries.get("files").expect("files lane entry").clone();
    let manifest_hash = field(&files_entry, "manifest_hash")
        .and_then(JsonValue::as_str)
        .expect("entry.manifest_hash")
        .to_string();
    let codec_version = field(&files_entry, "codec_version")
        .and_then(JsonValue::as_int)
        .expect("entry.codec_version");

    WriterJourney {
        root,
        blobs,
        manifest_hash,
        codec_version,
        entry_count: entries.len(),
        record_id: record.id().as_str().to_string(),
        record_serial: record.short_serial().unwrap().to_string(),
        record_integrity: record
            .value()
            .get("integrity")
            .and_then(JsonValue::as_str)
            .expect("record.integrity")
            .to_string(),
    }
}

/// Read back the scratch store's stamped config as a raw object.
pub(super) fn writer_config_object(journey: &WriterJourney) -> JsonObject {
    use checkpoint_format::config::STORE_FILE;
    let bytes = std::fs::read(journey.root.join(STORE_FILE)).expect("scratch store.json readable");
    checkpoint_format::parse_json_bytes(&bytes)
        .expect("scratch store.json parses")
        .into_object()
        .expect("store.json is an object")
}

/// `answers.writer_config_integrity`: the stamped store.json's integrity stamp.
///
/// The Rust init runs with its own entropy, so the comparison proceeds in two
/// asserted steps: (1) the config `init_store` ACTUALLY wrote must carry an
/// honest self-stamp (`matches_recomputed`, compared against the expected
/// doc's same flag); (2) with the fixture's PINNED KDF salt substituted and
/// the stamp recomputed over config − ["integrity"], the resulting integrity
/// hash must equal the original engine's — which structurally pins every other byte
/// of the config (schema versions, created_at, project/root ids, lanes
/// snapshot, scrypt settings) through the hash itself.
pub(super) fn writer_config_integrity_answer(expected: &ExpectedDoc, work: &Path) -> Produced {
    use checkpoint_format::{hash_canonical, omit};

    let journey = run_writer_journey(expected, work);
    let config = writer_config_object(&journey);
    let recomputed = hash_canonical(&JsonValue::Object(omit(&config, &["integrity"])))
        .expect("config re-stamp hashes");
    let stamped_honestly = matches!(config.get("integrity"), Some(actual) if actual.as_str() == Some(recomputed.as_str()));

    // Substitute the pinned entropy and restamp — what init would have written
    // given the fixture's salt. (JsonObject is insertion-ordered without
    // get_mut, so the settings block is rebuilt in place.)
    let kdf_salt = expected
        .constant_str("kdf_salt_b64")
        .expect("writer-basics carries constants.kdf_salt_b64");
    let mut substituted = config;
    {
        let mut settings = substituted
            .remove("settings")
            .and_then(JsonValue::into_object)
            .expect("config.settings");
        let mut kdf = settings
            .remove("env_key_kdf")
            .and_then(JsonValue::into_object)
            .expect("settings.env_key_kdf");
        kdf.set("salt", JsonValue::from(kdf_salt.as_str()));
        settings.set("env_key_kdf", JsonValue::Object(kdf));
        substituted.set("settings", JsonValue::Object(settings));
    }
    let integrity = hash_canonical(&JsonValue::Object(omit(&substituted, &["integrity"])))
        .expect("substituted config hashes");
    // The reported config is the stamped, salt-substituted one — the exact
    // object whose integrity hash is reported, so the comparator can pin
    // every other byte structurally.
    substituted.set("integrity", JsonValue::from(integrity.as_str()));

    Produced::Answer(JsonValue::Object(JsonObject::from([
        ("integrity", JsonValue::from(integrity.as_str())),
        ("matches_recomputed", JsonValue::Bool(stamped_honestly)),
        ("config", JsonValue::Object(substituted)),
    ])))
}

/// `answers.writer_blob_hashes`: each seeded content blob read back from its
/// CAS address and re-hashed independently.
pub(super) fn writer_blob_hashes_answer(expected: &ExpectedDoc, work: &Path) -> Produced {
    let journey = run_writer_journey(expected, work);
    let mut rows = Vec::new();
    for (path, hash, size) in &journey.blobs {
        let rel = format!("objects/{}/{}", &hash[..2], hash);
        let bytes = std::fs::read(journey.root.join(&rel)).expect("published blob readable");
        rows.push(JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(path.as_str())),
            ("hash", JsonValue::from(hash.as_str())),
            ("size", JsonValue::Int(*size as i64)),
            (
                "verified",
                JsonValue::Bool(checkpoint_format::sha256_hex(&bytes) == *hash),
            ),
        ])));
    }
    Produced::Answer(JsonValue::Array(rows))
}

/// `answers.writer_manifest_hash`: the record-facing files-lane entry.
pub(super) fn writer_manifest_hash_answer(expected: &ExpectedDoc, work: &Path) -> Produced {
    let journey = run_writer_journey(expected, work);
    Produced::Answer(JsonValue::Object(JsonObject::from([
        (
            "manifest_hash",
            JsonValue::from(journey.manifest_hash.as_str()),
        ),
        ("codec_version", JsonValue::Int(journey.codec_version)),
        ("entries", JsonValue::Int(journey.entry_count as i64)),
    ])))
}

/// `answers.writer_record_{id,serial,integrity}`: the minted record's identity.
pub(super) fn writer_record_answer(key: &str, expected: &ExpectedDoc, work: &Path) -> Produced {
    let journey = run_writer_journey(expected, work);
    let value = match key {
        "writer_record_id" => journey.record_id,
        "writer_record_serial" => journey.record_serial,
        "writer_record_integrity" => journey.record_integrity,
        other => unreachable!("produce routes only the three record keys here, got {other}"),
    };
    Produced::Answer(JsonValue::from(value.as_str()))
}

mod writer_lanes;

pub(super) use writer_lanes::{writer_lanes_identity_answer, writer_lanes_reconstruction_answer};
