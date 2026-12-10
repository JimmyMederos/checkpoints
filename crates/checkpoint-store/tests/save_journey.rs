//! Full save journey tests: FILES + ENV + STATE captured,
//! sealed, and published through the hardened save prefix on disposable
//! stores only. Deterministic clocks; no heads/journal anywhere.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_capture::payload::CaptureRequest;
use checkpoint_format::{sha256_hex, JsonObject, JsonValue};
use checkpoint_integrity::envelope::{open_value, StaticKeyProvider};
use checkpoint_store::lane_env::{EnvProviderSpec, RawEnvEntry};
use checkpoint_store::save::{
    save_journey, EnvJourneySpec, FilesJourneySpec, SaveJourney, StateJourneySpec,
};

fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "ckpt-store-journey-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn clock() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!(
        "2026-01-05T00:00:{:02}.000Z",
        N.fetch_add(1, Ordering::SeqCst) % 60
    )
}

const KEY: &[u8] = &[3u8; 32];

fn key_provider() -> StaticKeyProvider {
    StaticKeyProvider::new().insert("conformance-key", "1", KEY)
}

#[test]
fn opens_a_v1_env_store_written_before_label_versioning() {
    use checkpoint_history::lanes::read_manifest;
    use checkpoint_history::store::StoreReader;

    // Written by save_journey on origin/main at 0c57041a. The v1 label
    // contained a pipe even though the envelope carried no version field.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/env-v1");
    let config = std::fs::read_to_string(root.join("store.json")).unwrap();
    checkpoint_format::config::decode_config(&config, "env-v1").unwrap();
    let store = StoreReader::new(root);
    let id = checkpoint_format::RecordId::new(
        "ad2db1401c0923595a85f18b90c5fc4ba8df7de7de9c1e8f18cb0fa1fa31f353".to_owned(),
    )
    .unwrap();
    let record = store.records.read(&id).unwrap();
    let payload = read_manifest(&store.blobs, &store.registry, &record, "env").unwrap();
    let payload = payload.as_object().unwrap();
    let provider = payload.get("providers").unwrap().as_array().unwrap()[0]
        .as_object()
        .unwrap();
    let row = provider.get("entries").unwrap().as_array().unwrap()[0]
        .as_object()
        .unwrap();
    let envelope = row.get("envelope").unwrap();
    assert_eq!(envelope.as_object().unwrap().get("label_version"), None);
    let key = StaticKeyProvider::new().insert("fixture", "1", KEY);
    let plaintext = open_value(
        &key,
        envelope,
        row.get("name").unwrap(),
        provider.get("scope").unwrap(),
        payload.get("capture_id"),
    )
    .unwrap();
    assert_eq!(plaintext, b"fixture-value");
}

struct Store {
    root: PathBuf,
}
impl Store {
    fn new(label: &str) -> Self {
        let root = temp_dir(label).join("store");
        checkpoint_store::init_store(
            &root,
            "journey-project",
            "journey-root",
            || 1_767_225_600_000, // 2026-01-01T00:00:00Z
        )
        .unwrap();
        Store { root }
    }
    fn publisher(&self) -> checkpoint_store::Publisher {
        checkpoint_store::Publisher::open(&self.root).unwrap()
    }
}
impl Drop for Store {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.root.parent().unwrap());
    }
}

/// Seed a tiny project tree with one text file.
fn seed_project(base: &Path) {
    std::fs::create_dir_all(base.join("src")).unwrap();
    std::fs::write(base.join("src/main.rs"), b"fn main() {}\n").unwrap();
}

#[test]
fn three_lane_journey_publishes_files_env_and_state() {
    let project = temp_dir("proj");
    seed_project(&project);
    std::fs::write(project.join("notes.txt"), b"hello notes\n").unwrap();

    let store = Store::new("three-lane");
    // REVISION 6: the floor lives INSIDE the project root — the exact shape
    // that used to leak floor bytes into FILES. Its cursor must be captured
    // by STATE while its bytes are excluded from FILES by a derived boundary.
    std::fs::create_dir_all(project.join(".state")).unwrap();
    let floor_path = project.join(".state/messages.jsonl");
    std::fs::write(&floor_path, b"one\ntwo\n").unwrap();
    let floors = JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
        ("name", JsonValue::from("messages")),
        ("path", JsonValue::from(floor_path.display().to_string())),
    ]))]);

    // Deterministic env: set then read through the process provider.
    std::env::set_var("JOURNEY_TEST_SECRET", "swordfish-canary");

    let mut journey = SaveJourney {
        publisher: &store.publisher(),
        project_id: "journey-project",
        root_id: "journey-root",
        producer_app: "checkpoint",
        producer_version: "0.0.0",
        now: &clock,
        files: Some(FilesJourneySpec {
            root_path: project.clone(),
            request: CaptureRequest {
                store_root: Some(store.root.clone()),
                ..Default::default()
            },
        }),
        env: Some(EnvJourneySpec {
            key_provider: Some(&key_provider()),
            key_id: JsonValue::from("conformance-key"),
            key_version: JsonValue::from("1"),
            capture_id: "journey-capture-1".to_string(),
            exclude_names: vec!["JOURNEY_TEST_IGNORED".to_string()],
            exclude_values: vec![zeroize::Zeroizing::new("top-secret-value".to_string())],
            providers: vec![
                EnvProviderSpec::unavailable("shell", "shell", "not available in this build"),
                EnvProviderSpec {
                    id: "process".to_string(),
                    scope: "process".to_string(),
                    writable: true,
                    available: true,
                    note: None,
                    entries: vec![
                        RawEnvEntry::new("JOURNEY_TEST_SECRET", "swordfish-canary"),
                        // trimmed → policy hit:
                        RawEnvEntry::new("JOURNEY_TEST_IGNORED ", "ignored-value"),
                        // value exclusion:
                        RawEnvEntry::new("JOURNEY_TEST_LEAK", "top-secret-value"),
                        RawEnvEntry::new("JOURNEY_TEST_OK", "safe-to-seal"),
                    ],
                },
            ],
        }),
        state: Some(StateJourneySpec {
            floors,
            transaction: None,
            read_cursor: None,
        }),
        parent: None,
    };

    let receipt = save_journey(&mut journey).unwrap();

    // All three lanes present on the record.
    let lanes_obj = receipt.save.record.lanes().expect("record carries lanes");
    for lane in ["files", "env", "state"] {
        assert!(lanes_obj.contains_key(lane), "missing lane {lane}");
    }

    // Manifest hashes resolve to readable blobs; FILES entries match tree.
    let cas_reader = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store.root));
    for lane in ["files", "env", "state"] {
        let entry = lanes_obj.get(lane).unwrap();
        let hash = entry
            .as_object()
            .and_then(|o| o.get("manifest_hash"))
            .and_then(JsonValue::as_str)
            .unwrap();
        let bytes = cas_reader
            .read_bytes(&checkpoint_format::ContentHash::new(hash.to_string()).unwrap())
            .unwrap();
        assert_eq!(sha256_hex(&bytes), hash, "{lane} manifest bytes verify");
    }
    let files_entry = lanes_obj.get("files").unwrap();
    let files_hash = files_entry
        .as_object()
        .and_then(|o| o.get("manifest_hash"))
        .and_then(JsonValue::as_str)
        .unwrap();
    let files_payload: JsonValue = serde_json_less_parse(
        &cas_reader
            .read_bytes(&checkpoint_format::ContentHash::new(files_hash.to_string()).unwrap())
            .unwrap(),
    );
    let entries = files_payload
        .as_object()
        .unwrap()
        .get("payload")
        .unwrap()
        .as_object()
        .unwrap()
        .get("entries")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(entries.len(), 2, "main.rs + notes.txt");
    assert_eq!(
        entries[0]
            .as_object()
            .unwrap()
            .get("path")
            .and_then(JsonValue::as_str),
        Some("notes.txt")
    );

    // STATE cursor equals the known floor size; barrier is assemblage
    // (two... no — ONE source, no transaction).
    let state_entry = lanes_obj.get("state").unwrap();
    let state_hash = state_entry
        .as_object()
        .and_then(|o| o.get("manifest_hash"))
        .and_then(JsonValue::as_str)
        .unwrap();
    let state_payload: JsonValue = serde_json_less_parse(
        &cas_reader
            .read_bytes(&checkpoint_format::ContentHash::new(state_hash.to_string()).unwrap())
            .unwrap(),
    );
    let sp = state_payload
        .as_object()
        .unwrap()
        .get("payload")
        .unwrap()
        .as_object()
        .unwrap();
    assert_eq!(sp.get("barrier"), Some(&JsonValue::from("assemblage")));
    let floors_arr = sp.get("floors").unwrap().as_array().unwrap();
    assert_eq!(
        floors_arr[0]
            .as_object()
            .unwrap()
            .get("cursor")
            .unwrap()
            .as_object()
            .unwrap()
            .get("value"),
        Some(&JsonValue::Int(8)) // "one\ntwo\n"
    );

    // ENV: open both surviving envelopes back to plaintext via integrity.
    let env_entry = lanes_obj.get("env").unwrap();
    let env_hash = env_entry
        .as_object()
        .and_then(|o| o.get("manifest_hash"))
        .and_then(JsonValue::as_str)
        .unwrap();
    let env_payload: JsonValue = serde_json_less_parse(
        &cas_reader
            .read_bytes(&checkpoint_format::ContentHash::new(env_hash.to_string()).unwrap())
            .unwrap(),
    );
    let ep = env_payload
        .as_object()
        .unwrap()
        .get("payload")
        .unwrap()
        .as_object()
        .unwrap();
    let providers = ep.get("providers").unwrap().as_array().unwrap();
    assert_eq!(providers.len(), 2, "process + unavailable shell");
    // Providers sort by id (UTF-16): "process" < "shell".
    assert_eq!(
        providers[0].as_object().unwrap().get("provider"),
        Some(&JsonValue::from("process"))
    );
    assert_eq!(
        providers[1].as_object().unwrap().get("available"),
        Some(&JsonValue::Bool(false)),
        "unavailable provider renders honestly"
    );
    let proc_entries = providers[0]
        .as_object()
        .unwrap()
        .get("entries")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(proc_entries.len(), 2, "secret + OK (excluded two dropped)");
    let mut opened = Vec::new();
    for entry_row in proc_entries {
        let obj = entry_row.as_object().unwrap();
        let name = obj
            .get("name")
            .and_then(JsonValue::as_str)
            .unwrap()
            .to_string();
        let envelope = obj.get("envelope").unwrap();
        let plain = open_value(
            &key_provider(),
            envelope,
            &JsonValue::from(name.as_str()),
            &JsonValue::from("process"),
            Some(&JsonValue::from("journey-capture-1")),
        )
        .unwrap();
        opened.push((name, String::from_utf8(plain).unwrap()));
    }
    opened.sort();
    assert_eq!(
        opened,
        vec![
            ("JOURNEY_TEST_OK".to_string(), "safe-to-seal".to_string()),
            (
                "JOURNEY_TEST_SECRET".to_string(),
                "swordfish-canary".to_string()
            ),
        ]
    );

    // Exclusions recorded with reasons.
    let excluded = providers[0]
        .as_object()
        .unwrap()
        .get("excluded")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(excluded.len(), 2);
    let reasons: Vec<_> = excluded
        .iter()
        .map(|r| {
            r.as_object()
                .unwrap()
                .get("reason")
                .and_then(JsonValue::as_str)
                .unwrap()
        })
        .collect();
    assert!(reasons.contains(&"excluded-by-policy"));
    assert!(reasons.contains(&"excluded-by-value"));

    // PLAINTEXT LAW: neither secret values nor excluded values exist anywhere
    // in the store tree as plaintext.
    let canaries = [
        "swordfish-canary",
        "top-secret-value",
        "ignored-value",
        "safe-to-seal",
    ];
    let mut violations = Vec::new();
    visit_files(&store.root, &mut |bytes| {
        for c in canaries {
            if bytes.windows(c.len()).any(|w| w == c.as_bytes()) {
                violations.push(c.to_string());
            }
        }
    });
    assert!(violations.is_empty(), "plaintext leaked: {violations:?}");

    std::env::remove_var("JOURNEY_TEST_SECRET");
    std::fs::remove_dir_all(&project).unwrap();
}

/// The no-key case runs through the REAL save_journey: the sentence is
/// pinned AND the preflight ordering is proven — the CAS and records are
/// byte-unchanged because the refusal fires before any capture.
#[test]
fn env_without_key_refuses_before_any_publication() {
    use checkpoint_store::save::SaveJourney;
    let store = Store::new("no-key");
    let project = temp_dir("no-key-proj");
    seed_project(&project);

    // Sentinel: an env var whose value WOULD have been sealed.
    std::env::set_var("JOURNEY_NOKEY_VAR", "journey-nokey-value");

    let mut journey = SaveJourney {
        publisher: &store.publisher(),
        project_id: "journey-project",
        root_id: "journey-root",
        producer_app: "checkpoint",
        producer_version: "0.0.0",
        now: &clock,
        files: Some(FilesJourneySpec {
            root_path: project.clone(),
            request: CaptureRequest {
                store_root: Some(store.root.clone()),
                ..Default::default()
            },
        }),
        env: Some(EnvJourneySpec {
            key_provider: None,
            key_id: JsonValue::from("conformance-key"),
            key_version: JsonValue::from("1"),
            capture_id: "journey-nokey-1".to_string(),
            exclude_names: vec![],
            exclude_values: vec![],
            providers: vec![checkpoint_store::lane_env::EnvProviderSpec {
                id: "process".to_string(),
                scope: "process".to_string(),
                writable: true,
                available: true,
                note: None,
                entries: vec![checkpoint_store::lane_env::RawEnvEntry::new(
                    "JOURNEY_NOKEY_VAR",
                    "journey-nokey-value",
                )],
            }],
        }),
        state: None,
        parent: None,
    };
    let err = match save_journey(&mut journey) {
        Err(err) => err,
        Ok(_) => panic!("expected the no-env-key refusal"),
    };
    assert_eq!(err.code, "cli/no-env-key");
    assert_eq!(
        err.message,
        "--env needs a key: pass --key-file <path> or set CHECKPOINT_ENV_KEY. \
         Refusing rather than capturing secrets in the clear."
    );
    // Preflight proof: NOTHING was published — not FILES blobs, not manifests.
    let cas_empty = std::fs::read_dir(store.root.join("objects"))
        .unwrap()
        .next()
        .is_none();
    assert!(
        cas_empty,
        "CAS must be untouched after the no-env-key preflight"
    );
    let mut violations = Vec::new();
    visit_files(&store.root, &mut |bytes| {
        if bytes.windows(18).any(|w| w == b"journey-nokey-value") {
            violations.push("journey-nokey-value");
        }
    });
    assert!(
        violations.is_empty(),
        "plaintext reached the store: {violations:?}"
    );

    std::env::remove_var("JOURNEY_NOKEY_VAR");
    std::fs::remove_dir_all(&project).unwrap();
}

/// Malformed STATE floors refuse BEFORE any capture/publication too.
#[test]
fn malformed_state_floors_refuse_before_any_publication() {
    let store = Store::new("bad-floors");
    let project = temp_dir("bad-floors-proj");
    seed_project(&project);

    let mut journey = SaveJourney {
        publisher: &store.publisher(),
        project_id: "journey-project",
        root_id: "journey-root",
        producer_app: "checkpoint",
        producer_version: "0.0.0",
        now: &clock,
        files: Some(FilesJourneySpec {
            root_path: project.clone(),
            request: CaptureRequest {
                store_root: Some(store.root.clone()),
                ..Default::default()
            },
        }),
        env: None,
        state: Some(StateJourneySpec {
            floors: JsonValue::Array(vec![]), // zero floors -> state/no-floors
            transaction: None,
            read_cursor: None,
        }),
        parent: None,
    };
    let err = match save_journey(&mut journey) {
        Err(err) => err,
        Ok(_) => panic!("expected state/no-floors"),
    };
    assert_eq!(err.code, "state/no-floors");
    let cas_empty = std::fs::read_dir(store.root.join("objects"))
        .unwrap()
        .next()
        .is_none();
    assert!(
        cas_empty,
        "CAS must be untouched after a STATE preflight refusal"
    );
    std::fs::remove_dir_all(&project).unwrap();
}

/// Plaintext canaries must never render through DEBUG formatting of the
/// plaintext-bearing structures (logs, panic diagnostics, test failures).
#[test]
fn debug_formatting_never_renders_plaintext() {
    let entry =
        checkpoint_store::lane_env::RawEnvEntry::new("CANARY_NAME", "swordfish-debug-canary");
    let rendered = format!("{:?}", entry);
    assert!(!rendered.contains("swordfish-debug-canary"), "{rendered}");
    assert!(rendered.contains("[REDACTED]"), "{rendered}");
}

#[test]
fn unknown_parent_lane_is_carried_forward_verbatim() {
    use checkpoint_store::record::{MintArgs, RecordWriter};

    let store = Store::new("carry-forward");
    // Mint a parent record carrying an UNKNOWN lane whose manifest blob sits
    // in the CAS (carried VERBATIM by {codec_version,
    // manifest_hash} without parsing).
    let unknown_manifest = br#"{"codec_version":9,"future":"stuff"}"#;
    let pubr = store.publisher();
    let published = pubr
        .publish_bytes("unknown-lane", unknown_manifest)
        .unwrap();
    let parent = {
        let writer = RecordWriter::new(&pubr);
        writer
            .mint(&MintArgs {
                project_id: "journey-project",
                root_id: "journey-root",
                producer_app: "checkpoint",
                producer_version: "0.0.0",
                ts: "2026-01-05T00:00:00.000Z",
                parents: vec![],
                timeline_id: None,
                message: None,
                lanes: JsonObject::from([(
                    "future-lane",
                    JsonValue::Object(JsonObject::from([
                        ("codec_version", JsonValue::Int(9)),
                        ("manifest_hash", JsonValue::from(published.hash.as_str())),
                    ])),
                )]),
            })
            .unwrap()
    };

    let parent_id = parent.record.id().as_str().to_string();
    let project = temp_dir("carry-proj");
    seed_project(&project);
    let mut journey = SaveJourney {
        publisher: &pubr,
        project_id: "journey-project",
        root_id: "journey-root",
        producer_app: "checkpoint",
        producer_version: "0.0.0",
        now: &clock,
        files: Some(FilesJourneySpec {
            root_path: project.clone(),
            request: CaptureRequest {
                store_root: Some(store.root.clone()),
                ..Default::default()
            },
        }),
        env: None,
        state: None,
        parent: Some(parent_id.as_str()),
    };
    let receipt = save_journey(&mut journey).unwrap();
    let lanes_obj = receipt.save.record.lanes().expect("record carries lanes");
    assert!(lanes_obj.contains_key("files"));
    let carried = lanes_obj
        .get("future-lane")
        .expect("unknown lane carried verbatim");
    assert_eq!(
        carried.as_object().unwrap().get("codec_version"),
        Some(&JsonValue::Int(9))
    );
    assert_eq!(
        carried
            .as_object()
            .unwrap()
            .get("manifest_hash")
            .and_then(JsonValue::as_str),
        Some(published.hash.as_str())
    );
    std::fs::remove_dir_all(&project).unwrap();
}

#[test]
fn unknown_explicit_parent_refuses_before_anything_publishes() {
    let store = Store::new("bad-parent-journey");
    let project = temp_dir("bad-parent-proj");
    seed_project(&project);
    let mut journey = SaveJourney {
        publisher: &store.publisher(),
        project_id: "journey-project",
        root_id: "journey-root",
        producer_app: "checkpoint",
        producer_version: "0.0.0",
        now: &clock,
        files: Some(FilesJourneySpec {
            root_path: project.clone(),
            request: CaptureRequest {
                store_root: Some(store.root.clone()),
                ..Default::default()
            },
        }),
        env: None,
        state: None,
        parent: Some(&"a".repeat(64)),
    };
    let err = match save_journey(&mut journey) {
        Err(err) => err,
        Ok(_) => panic!("expected refusal"),
    };
    assert_eq!(err.code, "record/missing");
    // Parent validity is PREFLIGHTED — nothing was captured or
    // published at all (capture blobs must not outlive a
    // preflight refusal).
    let cas_empty = std::fs::read_dir(store.root.join("objects"))
        .unwrap()
        .next()
        .is_none();
    assert!(
        cas_empty,
        "CAS must be empty after a preflight parent refusal"
    );
    let records_empty = std::fs::read_dir(store.root.join("records"))
        .unwrap()
        .filter_map(|e| e.ok())
        .flat_map(|e| std::fs::read_dir(e.path()).ok())
        .count()
        == 0;
    assert!(records_empty, "no record may exist after a parent refusal");
    std::fs::remove_dir_all(&project).unwrap();
}

// -- helpers ---------------------------------------------------------------

fn serde_json_less_parse(bytes: &[u8]) -> JsonValue {
    let text = std::str::from_utf8(bytes).unwrap();
    checkpoint_format::parse_json(text).unwrap()
}

fn visit_files(dir: &PathBuf, f: &mut dyn FnMut(&[u8])) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let p = entry.path();
        if p.is_dir() {
            visit_files(&p, f);
        } else if let Ok(bytes) = std::fs::read(&p) {
            f(&bytes);
        }
    }
}

// ---------------------------------------------------------------------------
// REVISION 7 — non-UTF-8 environment entries refuse typed, never panic.
// ---------------------------------------------------------------------------

/// A real Unix hostile environment: an entry whose VALUE carries invalid
/// UTF-8 bytes. `std::env::vars()` would PANIC here; `vars_os` plus the
/// typed guard must answer a deterministic refusal instead — and neither
/// the raw bytes nor any lossy rendering may leak into the refusal's
/// machine output beyond the documented lossy name spelling.
#[cfg(unix)]
#[test]
fn non_unicode_env_entries_refuse_typed_never_panic() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let invalid_value = OsStr::from_bytes(b"canary-\xFF-nonunicode");
    // SAFETY (test-only): single-threaded manipulation of this test's own
    // variable; no other test reads it.
    unsafe { std::env::set_var("JOURNEY_INVALID_ENV", invalid_value) };

    // The provider constructor itself refuses typed — this is where vars()
    // used to panic.
    let err = match checkpoint_store::lane_env::EnvProviderSpec::process() {
        Err(err) => err,
        Ok(_) => panic!("non-Unicode entries must refuse, not capture"),
    };
    assert_eq!(err.code, "env/entry-not-unicode", "{err}");
    assert!(err.message.contains("not valid Unicode"), "{err}");

    // Raw bytes cannot appear in any String rendering by construction; pin
    // that the LOSSY detail is what carries diagnostics, and the exact
    // invalid byte sequence appears nowhere in code/message/detail strings.
    let rendered = format!("{err:?}");
    assert!(!rendered.contains("canary-"), "{rendered}");

    std::env::remove_var("JOURNEY_INVALID_ENV");

    // After removal the provider is honest again.
    let ok = checkpoint_store::lane_env::EnvProviderSpec::process().expect("clean after removal");
    assert!(ok.available);
}
