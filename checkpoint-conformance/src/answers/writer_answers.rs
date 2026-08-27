//! Writer conformance journeys.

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
use checkpoint_store::{init_store, save_prefix, SaveArgs};

use super::semantics::{field, utf16_cmp};
use super::Produced;
use crate::expected::ExpectedDoc;
use crate::inventory::Fixture;

/// Seeded writer-basics content, exactly mirroring the frozen generator.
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

/// Drive the whole Gate-2 prefix over the fixture's pinned inputs into a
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
    let outcome = init_store(&root, &project_id, &root_id, || epoch_ms as u64)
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
    // exactly the entries the JS mint built (whole-root capture, empty ignore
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
/// hash must equal the JS engine's — which structurally pins every other byte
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

// ---- Gate-2 Wave-2 multi-lane writer journey (writer-lanes) --------------------
//
// The Rust half of the writer-lanes fixture. Two journeys, per the fixture's
// documented determinism discipline (approach (b); see the fixture notes and
// PROVENANCE.md §"Envelope-RNG carve-out"):
//
// - IDENTITY (`writer_lanes_identity_answer`): the committed lane payloads are
//   republished through `checkpoint_store::save_prefix` into a fresh disposable
//   store and the minted record must be byte-identical to the JS-minted one.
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
/// drop), mirroring the JS mint's injected env map.
const WRITER_LANES_ENV_VARS: [(&str, &str); 2] = [
    ("CONFORMANCE_APP_HOME", "/opt/conformance"),
    ("CONFORMANCE_TOKEN", "s3cr3t-token-value"),
];

/// The static shell-adapter entry of writer-lanes.
const WRITER_LANES_SHELL_ENTRY: (&str, &str) = ("CONFORMANCE_SHELL_FLAG", "on");

/// Restores one env var to its prior state on drop (the JS mint injects an env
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
/// store this lane writes (GATE2-WAVE2-INTERFACES §ENV lane pins).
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

    let initialized = init_store(&store_root, &project_id, &root_id, || epoch_ms as u64)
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
            // Windows: the JS omits the mode field entirely and chmod honours
            // only the write bit (files-lane.mjs:359–365); read-only is the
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

    // Clock schedule (mirrors the JS mint exactly): env captured_at t2, state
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
    let mode_fact = files_entries
        .iter()
        .find(|row| field(row, "path").and_then(JsonValue::as_str) == Some("etc/app.conf"))
        .and_then(|row| field(row, "mode"))
        .and_then(JsonValue::as_int)
        .expect("mode fact row");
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
        ("mode_fact", JsonValue::Int(mode_fact)),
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

pub(super) fn writer_lanes_reconstruction_answer(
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
    let initialized = init_store(&store_root, &project_id, &root_id, || epoch_ms as u64)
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
pub(super) fn writer_lanes_identity_answer(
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
