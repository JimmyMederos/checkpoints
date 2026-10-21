use std::cell::Cell;
use std::ffi::OsString;
use std::path::Path;

use checkpoint_capture::payload::CaptureRequest;
use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::RecordId;
use checkpoint_history::read_manifest;
use checkpoint_history::store::StoreReader;
use checkpoint_integrity::envelope::{open_value, StaticKeyProvider};
use checkpoint_store::lane_env::EnvProviderSpec;
use checkpoint_store::save::{
    save_journey, EnvJourneySpec, FilesJourneySpec, SaveJourney, StateJourneySpec,
};
use checkpoint_store::{init_store_legacy_loose, save_prefix, SaveArgs};

use super::super::semantics::{field, utf16_cmp};
use super::super::Produced;
use crate::expected::ExpectedDoc;
use crate::inventory::Fixture;

// ---- multi-lane writer journey (writer-lanes) --------------------
//
// The Rust half of the writer-lanes fixture. Two journeys, per the fixture's
// documented determinism discipline (approach (b); see the fixture notes and
// PROVENANCE.md §"Envelope-RNG carve-out"):
//
// - IDENTITY (`writer_lanes_identity_answer`): the committed lane payloads are
//   republished through `checkpoint_store::save_prefix` into a fresh disposable
//   store and the minted record must be byte-identical to the originally minted one.
//   The ONE entropy carve-out: the env payload rides over verbatim, because its
//   envelope salts/nonces are entropy no re-seal can reproduce. Everything else
//   about the record (id/integrity/serial over identical manifests, producer,
//   ts, empty parents) is genuinely recomputed by the Rust record path.
//
// - RECONSTRUCTION (`writer_lanes_reconstruction_answer`): a genuine
//   `checkpoint_store::save_journey` recaptures ALL THREE lanes from the same
//   logical inputs — seeded tree in a temp project root; ENV entries read from
//   the LIVE process environment (vars set in-test, restored on drop) plus a
//   static shell-adapter provider; STATE floors as temp files of known sizes
//   observed by the default stat cursor with NO transaction token — and the
//   answers assert only what is deterministic across engines: the files-lane
//   manifest hash EXACTLY (no envelope, no absolute path enters it), each
//   envelope OPENED back to plaintext via integrity `open_value` compared by
//   plaintext sha256, and the state barrier/window/cursors exactly.

/// The seeded files of writer-lanes — EXACT mirrors of `WRITER_LANES_SEEDS` in
/// `gen/generate.mjs` (changing either side without the other is a corpus
/// defect the certify gate turns red).
const WRITER_LANES_SEEDS: [(&str, &str, u32); 3] = [
    ("etc/app.conf", "mode fact: 0o600\n", 0o600),
    ("notes.txt", "writer-lanes notes\n", 0o644),
    ("run.sh", "#!/bin/sh\necho writer-lanes\n", 0o755),
];

/// The two live-process env entries of writer-lanes (set in-test, restored on
/// drop), mirroring the original mint's injected env map.
const WRITER_LANES_ENV_VARS: [(&str, &str); 2] = [
    ("CONFORMANCE_APP_HOME", "/opt/conformance"),
    ("CONFORMANCE_TOKEN", "s3cr3t-token-value"),
];

/// The static shell-adapter entry of writer-lanes.
const WRITER_LANES_SHELL_ENTRY: (&str, &str) = ("CONFORMANCE_SHELL_FLAG", "on");

/// Restores one env var to its prior state on drop (the original mint injects an env
/// MAP; the Rust process provider reads the LIVE environment, so the test sets
/// the vars and MUST restore them).
pub(super) struct EnvVarGuard {
    name: &'static str,
    prior: Option<OsString>,
}

impl EnvVarGuard {
    fn set(name: &'static str, value: &str) -> EnvVarGuard {
        let prior = std::env::var_os(name);
        std::env::set_var(name, value);
        EnvVarGuard { name, prior }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match &self.prior {
            Some(prior) => std::env::set_var(self.name, prior),
            None => std::env::remove_var(self.name),
        }
    }
}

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

/// The plaintext-law tripwire: raw secret values NEVER persist anywhere in a
/// store this lane writes.
pub(super) fn assert_no_plaintext_in_store(root: &Path) {
    fn walk(dir: &Path, needle: &[u8]) {
        for entry in std::fs::read_dir(dir).expect("store walk readdir") {
            let entry = entry.expect("store walk entry");
            let path = entry.path();
            if path.is_dir() {
                walk(&path, needle);
            } else {
                let bytes = std::fs::read(&path).unwrap_or_default();
                assert!(
                    !bytes.windows(needle.len()).any(|window| window == needle),
                    "plaintext law violated: canary value found in {}",
                    path.display()
                );
            }
        }
    }
    walk(root, WRITER_LANES_ENV_VARS[1].1.as_bytes());
}

/// Everything the reconstruction journey produced.
pub(super) struct WriterLanesReconstruction {
    files_entry: JsonValue,
    files_entry_count: i64,
    env_shape: JsonValue,
    env_open_roundtrip: Vec<JsonValue>,
    state_barrier: String,
    state_window: JsonValue,
    state_cursors: Vec<JsonValue>,
}

/// Run the genuine three-lane save journey over the fixture's logical inputs
/// into a disposable temp store, then read every lane payload back through the
/// verifying manifest reader.
pub(super) fn run_writer_lanes_reconstruction(
    expected: &ExpectedDoc,
    work: &Path,
) -> WriterLanesReconstruction {
    let (project_id, root_id, files_root_id, epoch_ms, producer_app, producer_version) =
        writer_lanes_constants(expected);
    let capture_id = expected
        .constant_str("env_capture_id")
        .expect("writer-lanes carries constants.env_capture_id");

    // Scratch layout: the store, the captured project root, and the floors
    // (outside the project root — floors are observed by STATE, never captured
    // as FILES).
    let base = work.join("writer-lanes-journey");
    let _ = std::fs::remove_dir_all(&base);
    let store_root = base.join("store");
    let project_root = base.join("project");
    let floors_dir = base.join("floors-writer-lanes");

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
    std::fs::create_dir_all(&floors_dir).expect("floors mkdir");
    for (name, size) in [("alpha", 4096usize), ("beta", 8192)] {
        std::fs::write(floors_dir.join(format!("{name}.log")), vec![0u8; size])
            .expect("floor write");
    }

    // The live-env entries: set then restored. The provider reads the WHOLE
    // live environment at capture time — that is the point of exercising the
    // real process provider; only the seeded names are asserted downstream.
    let _guards: Vec<EnvVarGuard> = WRITER_LANES_ENV_VARS
        .iter()
        .map(|(name, value)| EnvVarGuard::set(name, value))
        .collect();

    let process_spec = EnvProviderSpec::process().expect("process env provider readable");

    // Clock schedule (mirrors the original mint exactly): env captured_at t2, state
    // window started/ended t3/t4 (capture_floor_cursors calls now() once per
    // boundary; both floors are readable so there are no extra reads), record
    // ts t5. The FILES leg pins ITS timestamp via CaptureRequest.captured_at
    // (=t1) independently of this closure.
    let clock = Cell::new(epoch_ms + 2000);
    let now = || {
        let current = clock.get();
        clock.set(current + 1000);
        checkpoint_store::iso_ms_utc(current)
    };

    let key_provider = StaticKeyProvider::new().insert("conformance-key", "1", &[0x03; 32]);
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

    let mut journey = SaveJourney {
        publisher: initialized.store.publisher(),
        project_id: &project_id,
        root_id: &root_id,
        producer_app: &producer_app,
        producer_version: &producer_version,
        now: &now,
        files: Some(FilesJourneySpec {
            root_path: project_root,
            request: CaptureRequest {
                root_id: Some(files_root_id),
                captured_at: Some(checkpoint_store::iso_ms_utc(epoch_ms + 1000)),
                ..Default::default()
            },
        }),
        env: Some(EnvJourneySpec {
            key_provider: Some(&key_provider),
            key_id: JsonValue::from("conformance-key"),
            key_version: JsonValue::from("1"),
            capture_id,
            exclude_names: vec![],
            exclude_values: vec![],
            providers: vec![
                EnvProviderSpec {
                    id: "shell-adapter".to_string(),
                    scope: "shell".to_string(),
                    writable: true,
                    available: true,
                    note: None,
                    entries: vec![checkpoint_store::lane_env::RawEnvEntry::new(
                        WRITER_LANES_SHELL_ENTRY.0,
                        WRITER_LANES_SHELL_ENTRY.1,
                    )],
                },
                process_spec,
            ],
        }),
        state: Some(StateJourneySpec {
            floors: floors_json,
            transaction: None,
            read_cursor: None,
        }),
        parent: None,
    };
    let receipt = save_journey(&mut journey).expect("writer-lanes journey: save_journey");
    drop(_guards);

    // Plaintext law before anything else.
    assert_no_plaintext_in_store(&store_root);

    // Read every lane payload back through the verifying reader.
    let reader = StoreReader::new(&store_root);
    let record = sole_record(&reader, "writer-lanes journey record");
    let files_payload = read_manifest(&reader.blobs, &reader.registry, &record, "files")
        .expect("journey files payload");
    let env_payload = read_manifest(&reader.blobs, &reader.registry, &record, "env")
        .expect("journey env payload");
    let state_payload = read_manifest(&reader.blobs, &reader.registry, &record, "state")
        .expect("journey state payload");

    // FILES: receipt-facing entry + payload facts.
    let files_lane_entry = receipt
        .save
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

    // ENV shape: everything pinned here is engine-independent wire shape.
    let env_providers: Vec<JsonValue> = field(&env_payload, "providers")
        .and_then(JsonValue::as_array)
        .expect("env providers")
        .to_vec();
    let mut shell_entries = None;
    let mut provider_rows = Vec::new();
    for provider in &env_providers {
        let get = |key: &str| field(provider, key).cloned().unwrap_or(JsonValue::Null);
        let id = get("provider");
        if id.as_str() == Some("shell-adapter") {
            shell_entries = Some(
                field(provider, "entries")
                    .and_then(JsonValue::as_array)
                    .map(<[JsonValue]>::len),
            );
        }
        provider_rows.push((
            get("provider"),
            JsonObject::from([
                ("available", get("available")),
                ("note", get("note")),
                ("provider", id.clone()),
                ("scope", get("scope")),
                ("writable", get("writable")),
            ]),
        ));
    }
    provider_rows.sort_by(|a, b| utf16_cmp(a.0.as_str().unwrap_or(""), b.0.as_str().unwrap_or("")));
    let provider_rows: Vec<JsonValue> = provider_rows
        .into_iter()
        .map(|(_, object)| JsonValue::Object(object))
        .collect();
    let env_shape = JsonValue::Object(JsonObject::from([
        (
            "captured_at",
            field(&env_payload, "captured_at")
                .cloned()
                .unwrap_or(JsonValue::Null),
        ),
        (
            "capture_id",
            field(&env_payload, "capture_id")
                .cloned()
                .unwrap_or(JsonValue::Null),
        ),
        ("providers", JsonValue::Array(provider_rows)),
        (
            "shell_entries",
            JsonValue::Int(
                shell_entries
                    .expect("shell-adapter present")
                    .expect("shell entries array") as i64,
            ),
        ),
    ]));

    // ENV open-roundtrip: open the SEEDED entries back to plaintext through
    // integrity open_value and pin the sha256 of the plaintext. Envelope bytes
    // carry entropy and are never compared.
    let capture_id_json = field(&env_payload, "capture_id")
        .cloned()
        .unwrap_or(JsonValue::Null);
    let mut opened_rows: Vec<(String, JsonObject)> = Vec::new();
    for provider in &env_providers {
        let scope = field(provider, "scope")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        let entries = field(provider, "entries")
            .and_then(JsonValue::as_array)
            .expect("provider entries");
        for sealed in entries {
            let name = field(sealed, "name")
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            let seeded = WRITER_LANES_ENV_VARS
                .iter()
                .any(|(var_name, _)| *var_name == name)
                || WRITER_LANES_SHELL_ENTRY.0 == name;
            if !seeded {
                continue;
            }
            let envelope = field(sealed, "envelope").cloned().expect("envelope");
            let plaintext = open_value(
                &key_provider,
                &envelope,
                &JsonValue::from(name),
                &JsonValue::from(scope),
                Some(&capture_id_json),
            )
            .expect("sealed seeded entry opens");
            let mut row = JsonObject::from([
                ("name", JsonValue::from(name)),
                ("scope", JsonValue::from(scope)),
                ("size", JsonValue::Int(plaintext.len() as i64)),
                (
                    "value_sha256",
                    JsonValue::from(checkpoint_format::sha256_hex(&plaintext).as_str()),
                ),
            ]);
            row.set("name", JsonValue::from(name));
            opened_rows.push((name.to_string(), row));
        }
    }
    opened_rows.sort_by(|a, b| utf16_cmp(&a.0, &b.0));
    let env_open_roundtrip = opened_rows
        .into_iter()
        .map(|(_, object)| JsonValue::Object(object))
        .collect();

    // STATE: barrier/window/cursors are fully deterministic given the pinned
    // clock schedule and floor sizes.
    let state_barrier = field(&state_payload, "barrier")
        .and_then(JsonValue::as_str)
        .expect("state barrier")
        .to_string();
    let state_window = field(&state_payload, "window")
        .cloned()
        .expect("state window");
    let state_cursors = field(&state_payload, "floors")
        .and_then(JsonValue::as_array)
        .expect("state floors")
        .iter()
        .map(|floor| {
            JsonValue::Object(JsonObject::from([
                (
                    "cursor",
                    field(floor, "cursor").cloned().unwrap_or(JsonValue::Null),
                ),
                (
                    "name",
                    field(floor, "name").cloned().unwrap_or(JsonValue::Null),
                ),
                (
                    "state",
                    field(floor, "state").cloned().unwrap_or(JsonValue::Null),
                ),
            ]))
        })
        .collect::<Vec<_>>();

    WriterLanesReconstruction {
        files_entry,
        files_entry_count,
        env_shape,
        env_open_roundtrip,
        state_barrier,
        state_window,
        state_cursors,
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
        "writer_lanes_env_shape" => journey.env_shape,
        "writer_lanes_env_open_roundtrip" => JsonValue::Array(journey.env_open_roundtrip),
        "writer_lanes_state_barrier" => JsonValue::from(journey.state_barrier.as_str()),
        "writer_lanes_state_window" => journey.state_window,
        "writer_lanes_state_cursors" => JsonValue::Array(journey.state_cursors),
        other => {
            unreachable!("produce routes only the seven reconstruction keys here, got {other}")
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
