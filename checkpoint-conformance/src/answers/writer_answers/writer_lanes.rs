use std::path::Path;

use checkpoint_capture::payload::CaptureRequest;
use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::RecordId;
use checkpoint_history::read_manifest;
use checkpoint_history::store::StoreReader;
use checkpoint_store::save::captured_files_lane;
use checkpoint_store::{init_store_legacy_loose, save_prefix, SaveArgs};

use super::super::semantics::field;
use super::super::Produced;
use crate::expected::ExpectedDoc;
use crate::inventory::Fixture;

// ---- multi-lane writer journey (writer-lanes) --------------------
//
// The Rust half of the writer-lanes fixture, whose checkpoint has a files, an
// env and a state lane. ckpt writes only the first of them now:
//
// - IDENTITY (`writer_lanes_identity_answer`): the committed lane payloads are
//   republished through `checkpoint_store::save_prefix` into a fresh disposable
//   store and the minted record must be byte-identical to the originally minted one.
//   The ONE entropy carve-out: the env payload rides over verbatim, because its
//   envelope salts/nonces are entropy no re-seal can reproduce. Everything else
//   about the record (id/integrity/serial over identical manifests, producer,
//   ts, empty parents) is genuinely recomputed by the Rust record path.
//
// - RECONSTRUCTION (`writer_lanes_reconstruction_answer`): the seeded tree is
//   saved again the way `ckpt save` does it, and the files-lane manifest hash
//   must be the original's (no absolute path enters it).

/// The seeded files of writer-lanes — EXACT mirrors of `WRITER_LANES_SEEDS` in
/// `gen/generate.mjs` (changing either side without the other is a corpus
/// defect the certify gate turns red).
const WRITER_LANES_SEEDS: [(&str, &str, u32); 3] = [
    ("etc/app.conf", "mode fact: 0o600\n", 0o600),
    ("notes.txt", "writer-lanes notes\n", 0o644),
    ("run.sh", "#!/bin/sh\necho writer-lanes\n", 0o755),
];

pub(super) fn writer_lanes_constants(
    expected: &ExpectedDoc,
) -> (String, String, String, i64, String, String) {
    let project_id = expected
        .constant_str("project_id")
        .expect("constants.project_id");
    let root_id = expected.constant_str("root_id").expect("constants.root_id");
    let files_root_id = expected
        .constant_str("files_root_id")
        .expect("writer-lanes carries constants.files_root_id");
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
    (
        project_id,
        root_id,
        files_root_id,
        epoch_ms,
        producer_app,
        producer_version,
    )
}

/// One verified record out of a single-record store.
pub(super) fn sole_record(
    store: &StoreReader,
    label: &str,
) -> checkpoint_format::records::CheckpointRecord {
    let ids = store.records.list_ids().expect(label);
    assert_eq!(ids.len(), 1, "{label}: expected exactly one record");
    let id = RecordId::new(ids[0].clone()).expect("record id");
    store.records.read(&id).expect(label)
}

/// Everything the reconstruction journey produced.
pub(super) struct WriterLanesReconstruction {
    files_entry: JsonValue,
    files_entry_count: i64,
}

/// Save the fixture's seeded tree into a disposable temp store, then read the
/// files lane back through the verifying manifest reader.
pub(super) fn run_writer_lanes_reconstruction(
    expected: &ExpectedDoc,
    work: &Path,
) -> WriterLanesReconstruction {
    let (project_id, root_id, files_root_id, epoch_ms, producer_app, producer_version) =
        writer_lanes_constants(expected);
    let base = work.join("writer-lanes-journey");
    let _ = std::fs::remove_dir_all(&base);
    let store_root = base.join("store");
    let project_root = base.join("project");

    let initialized =
        init_store_legacy_loose(&store_root, &project_id, &root_id, || epoch_ms as u64)
            .expect("writer-lanes journey: init_store");

    for (path, text, mode) in WRITER_LANES_SEEDS.iter() {
        let full = project_root.join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
        std::fs::create_dir_all(full.parent().expect("seed parent")).expect("seed mkdir");
        std::fs::write(&full, text).expect("seed write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&full, std::fs::Permissions::from_mode(*mode))
                .expect("seed chmod");
        }
        #[cfg(not(unix))]
        {
            // Windows: the mode field is omitted entirely and chmod honours
            // only the write bit; read-only is the
            // one enforceable fact.
            let readonly = (*mode & 0o200) == 0;
            let mut perms = std::fs::metadata(&full).expect("seed stat").permissions();
            perms.set_readonly(readonly);
            std::fs::set_permissions(&full, perms).expect("seed chmod");
        }
    }
    let publisher = initialized.store.publisher();
    let files = captured_files_lane(
        publisher,
        &project_root,
        &CaptureRequest {
            root_id: Some(files_root_id),
            captured_at: Some(checkpoint_store::iso_ms_utc(epoch_ms + 1000)),
            ..Default::default()
        },
    )
    .expect("writer-lanes journey: capture");
    let ts = checkpoint_store::iso_ms_utc(epoch_ms + 5000);
    let receipt = save_prefix(
        publisher,
        &project_id,
        &root_id,
        &SaveArgs {
            producer_app: &producer_app,
            producer_version: &producer_version,
            source_tree: Some(&project_root),
            ..SaveArgs::new(vec![("files".to_string(), files)], &ts)
        },
    )
    .expect("writer-lanes journey: save");

    // Read the payload back through the verifying reader.
    let reader = StoreReader::new(&store_root);
    let record = sole_record(&reader, "writer-lanes journey record");
    let files_payload = read_manifest(&reader.blobs, &reader.registry, &record, "files")
        .expect("journey files payload");

    // FILES: receipt-facing entry + payload facts.
    let files_lane_entry = receipt
        .entries
        .get("files")
        .cloned()
        .expect("files lane entry");
    let files_entries = field(&files_payload, "entries")
        .and_then(JsonValue::as_array)
        .expect("files payload entries");
    let mode_row = files_entries
        .iter()
        .find(|row| field(row, "path").and_then(JsonValue::as_str) == Some("etc/app.conf"))
        .and_then(|row| field(row, "mode"))
        .and_then(JsonValue::as_int);
    // Windows observes no POSIX modes, so capture omits the field there and
    // the fact does not exist (the row that carries it is reported not-run on
    // Windows by the gate; it is never answered with an invented mode).
    let mode_fact = if cfg!(windows) {
        assert!(mode_row.is_none(), "Windows capture recorded a mode");
        JsonValue::Null
    } else {
        JsonValue::Int(mode_row.expect("mode fact row"))
    };
    let files_entry = JsonValue::Object(JsonObject::from([
        (
            "manifest_hash",
            field(&files_lane_entry, "manifest_hash")
                .cloned()
                .expect("manifest_hash"),
        ),
        (
            "codec_version",
            field(&files_lane_entry, "codec_version")
                .cloned()
                .expect("codec_version"),
        ),
        ("mode_fact", mode_fact),
        (
            "paths",
            JsonValue::Array(
                files_entries
                    .iter()
                    .filter_map(|row| field(row, "path").cloned())
                    .collect(),
            ),
        ),
    ]));
    let files_entry_count = files_entries.len() as i64;

    WriterLanesReconstruction {
        files_entry,
        files_entry_count,
    }
}

pub(in crate::answers) fn writer_lanes_reconstruction_answer(
    key: &str,
    expected: &ExpectedDoc,
    work: &Path,
) -> Produced {
    let journey = run_writer_lanes_reconstruction(expected, work);
    let value = match key {
        "writer_lanes_files_entry" => journey.files_entry,
        "writer_lanes_files_entry_count" => JsonValue::Int(journey.files_entry_count),
        other => {
            unreachable!("produce routes only the two reconstruction keys here, got {other}")
        }
    };
    Produced::Answer(value)
}

/// Everything the identity (carve-out) journey produced.
pub(super) struct WriterLanesIdentity {
    record_id: String,
    serial: String,
    integrity: String,
    lanes: JsonValue,
}

/// Republish THE COMMITTED lane payloads through checkpoint-store's save
/// prefix into a fresh disposable store and return the minted record's
/// identity facts. This is the fixture's ONE documented entropy carve-out:
/// the env payload (whose envelope salts/nonces are entropy) rides over
/// verbatim, while the record itself — id, integrity stamp, serial over
/// identical lane manifests, producer identity, ts, empty parents — is
/// genuinely recomputed by the Rust record path.
pub(super) fn run_writer_lanes_identity(
    fixture: &Fixture,
    expected: &ExpectedDoc,
    work: &Path,
) -> WriterLanesIdentity {
    let (project_id, root_id, _files_root_id, epoch_ms, producer_app, producer_version) =
        writer_lanes_constants(expected);

    let base = work.join("writer-lanes-identity");
    let _ = std::fs::remove_dir_all(&base);
    let store_root = base.join("store");
    let initialized =
        init_store_legacy_loose(&store_root, &project_id, &root_id, || epoch_ms as u64)
            .expect("writer-lanes identity: init_store");

    // The committed payloads, read through the verifying reader against the
    // FIXTURE (read-only; the hash gate brackets the whole run).
    let reader = StoreReader::new(&fixture.store_dir);
    let record = sole_record(&reader, "writer-lanes fixture record");
    let ts = record
        .value()
        .get("ts")
        .and_then(JsonValue::as_str)
        .expect("fixture record ts")
        .to_string();
    let mut lanes = Vec::new();
    for lane in ["env", "files", "state"] {
        let payload = read_manifest(&reader.blobs, &reader.registry, &record, lane)
            .unwrap_or_else(|err| panic!("committed {lane} payload: {err}"));
        lanes.push((lane.to_string(), payload));
    }

    let args = SaveArgs {
        lanes,
        producer_app: &producer_app,
        producer_version: &producer_version,
        ts: &ts,
        parent: None,
        source_tree: None,
        message: None,
    };
    let receipt = save_prefix(initialized.store.publisher(), &project_id, &root_id, &args)
        .expect("writer-lanes identity: save_prefix");

    let minted = receipt.record;
    WriterLanesIdentity {
        record_id: minted.id().as_str().to_string(),
        serial: minted.short_serial().expect("short_serial").to_string(),
        integrity: minted
            .value()
            .get("integrity")
            .and_then(JsonValue::as_str)
            .expect("record.integrity")
            .to_string(),
        lanes: JsonValue::Object(receipt.entries.clone()),
    }
}

/// `writer_lanes_record_{id,integrity}` / `writer_lanes_serial` /
/// `writer_lanes_lane_entries`: the identity (carve-out) journey's facts.
pub(in crate::answers) fn writer_lanes_identity_answer(
    key: &str,
    fixture: &Fixture,
    expected: &ExpectedDoc,
    work: &Path,
) -> Produced {
    let journey = run_writer_lanes_identity(fixture, expected, work);
    let value = match key {
        "writer_lanes_record_id" => JsonValue::from(journey.record_id.as_str()),
        "writer_lanes_serial" => JsonValue::from(journey.serial.as_str()),
        "writer_lanes_record_integrity" => JsonValue::from(journey.integrity.as_str()),
        "writer_lanes_lane_entries" => journey.lanes,
        other => unreachable!("produce routes only the four identity keys here, got {other}"),
    };
    Produced::Answer(value)
}
