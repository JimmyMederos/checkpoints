//! Public boundary and hostile-provider pins for ENV restore.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_history::store::StoreReader;
use checkpoint_integrity::envelope::StaticKeyProvider;
use checkpoint_store::heads::{HeadStore, MoveOptions};
use checkpoint_store::lane_env::{EnvProviderSpec, RawEnvEntry};
use checkpoint_store::save::{save_journey, EnvJourneySpec, SaveJourney};
use checkpoint_store::{init_store, Publisher};
use checkpoint_verbs::{
    restore_env, EnvApplyOutcome, EnvRestoreOutcome, EnvRestoreProvider, EnvRestoreRequest,
};

struct Provider;

impl EnvRestoreProvider for Provider {
    fn name(&self) -> &str {
        "process"
    }

    fn scope(&self) -> &str {
        "process"
    }

    fn can_write(&self) -> bool {
        true
    }

    fn apply(&self, patch: &JsonObject, _scope: &str) -> Result<EnvApplyOutcome, CheckpointError> {
        Ok(EnvApplyOutcome {
            applied: patch.len() as i64,
            patch: patch.clone(),
            note: None,
        })
    }
}

struct CountingProvider {
    name: &'static str,
    scope: &'static str,
    calls: AtomicUsize,
}

struct MovingProvider {
    root: PathBuf,
    target: String,
    calls: AtomicUsize,
}

impl EnvRestoreProvider for MovingProvider {
    fn name(&self) -> &str {
        "process"
    }
    fn scope(&self) -> &str {
        "process"
    }
    fn can_write(&self) -> bool {
        let publisher = Publisher::open(&self.root).unwrap();
        HeadStore::new(&publisher)
            .move_head(
                "main",
                &self.target,
                &MoveOptions {
                    reason: "stale-source-test",
                },
            )
            .unwrap();
        true
    }
    fn apply(&self, patch: &JsonObject, _scope: &str) -> Result<EnvApplyOutcome, CheckpointError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(EnvApplyOutcome {
            applied: patch.len() as i64,
            patch: patch.clone(),
            note: None,
        })
    }
}

struct ReadOnlyProvider;

impl EnvRestoreProvider for ReadOnlyProvider {
    fn name(&self) -> &str {
        "process"
    }
    fn scope(&self) -> &str {
        "process"
    }
    fn can_write(&self) -> bool {
        false
    }
    fn apply(&self, _patch: &JsonObject, _scope: &str) -> Result<EnvApplyOutcome, CheckpointError> {
        panic!("read-only provider must not be called")
    }
}

struct DeletingProvider {
    root: PathBuf,
    calls: AtomicUsize,
}

impl EnvRestoreProvider for DeletingProvider {
    fn name(&self) -> &str {
        "process"
    }
    fn scope(&self) -> &str {
        "process"
    }
    fn can_write(&self) -> bool {
        std::fs::remove_file(self.root.join("heads/main.json")).unwrap();
        true
    }
    fn apply(&self, _patch: &JsonObject, _scope: &str) -> Result<EnvApplyOutcome, CheckpointError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        panic!("deleted head must stale-refuse before apply")
    }
}

impl EnvRestoreProvider for CountingProvider {
    fn name(&self) -> &str {
        self.name
    }
    fn scope(&self) -> &str {
        self.scope
    }
    fn can_write(&self) -> bool {
        true
    }
    fn apply(&self, patch: &JsonObject, _scope: &str) -> Result<EnvApplyOutcome, CheckpointError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(EnvApplyOutcome {
            applied: patch.len() as i64,
            patch: patch.clone(),
            note: None,
        })
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "checkpoint-restore-env-{tag}-{}-{}-{}",
            std::process::id(),
            {
                // The clock alone is not unique (a coarse Windows timer gives two
                // parallel tests the same reading); this counter is.
                static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            },
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn key() -> StaticKeyProvider {
    StaticKeyProvider::new().insert("checkpoint-env", "1", &[7_u8; 32])
}

fn env_store_many(
    tag: &str,
    providers: Vec<EnvProviderSpec>,
) -> (TempDir, StoreReader, StaticKeyProvider) {
    let temp = TempDir::new(tag);
    init_store(&temp.0, "p", "r", || 1_767_225_600_000).unwrap();
    let publisher = Publisher::open(&temp.0).unwrap();
    let key = key();
    let clock = || "2026-08-28T12:00:00.000Z".to_string();
    let mut journey = SaveJourney {
        publisher: &publisher,
        project_id: "p",
        root_id: "r",
        producer_app: "test",
        producer_version: "1",
        now: &clock,
        files: None,
        env: Some(EnvJourneySpec {
            key_provider: Some(&key),
            key_id: JsonValue::from("checkpoint-env"),
            key_version: JsonValue::Int(1),
            capture_id: "capture-1".to_string(),
            exclude_names: Vec::new(),
            exclude_values: Vec::new(),
            providers,
        }),
        state: None,
        parent: None,
    };
    let receipt = save_journey(&mut journey).unwrap();
    let heads = checkpoint_store::heads::HeadStore::new(&publisher);
    heads
        .create(
            "main",
            receipt.save.record.id().as_str(),
            &Default::default(),
        )
        .unwrap();
    heads.set_current("main").unwrap();
    (temp, StoreReader::new(publisher.paths().root.clone()), key)
}

fn env_store(
    tag: &str,
    provider_name: &str,
    scope: &str,
    entries: Vec<RawEnvEntry>,
) -> (TempDir, StoreReader, StaticKeyProvider) {
    env_store_many(
        tag,
        vec![EnvProviderSpec {
            id: provider_name.to_string(),
            scope: scope.to_string(),
            writable: true,
            available: true,
            note: None,
            entries,
        }],
    )
}

fn mint_second_record(root: &std::path::Path, key: &StaticKeyProvider) -> String {
    let publisher = Publisher::open(root).unwrap();
    let clock = || "2026-08-28T12:01:00.000Z".to_string();
    let mut journey = SaveJourney {
        publisher: &publisher,
        project_id: "p",
        root_id: "r",
        producer_app: "test",
        producer_version: "1",
        now: &clock,
        files: None,
        env: Some(EnvJourneySpec {
            key_provider: Some(key),
            key_id: JsonValue::from("checkpoint-env"),
            key_version: JsonValue::Int(1),
            capture_id: "capture-2".to_string(),
            exclude_names: Vec::new(),
            exclude_values: Vec::new(),
            providers: vec![EnvProviderSpec {
                id: "process".into(),
                scope: "process".into(),
                writable: true,
                available: true,
                note: None,
                entries: vec![RawEnvEntry::new("SECOND", "record")],
            }],
        }),
        state: None,
        parent: None,
    };
    save_journey(&mut journey)
        .unwrap()
        .save
        .record
        .id()
        .as_str()
        .to_string()
}

#[test]
fn frozen_restore_env_public_surface_compiles() {
    let provider = Provider;
    let providers: [&dyn EnvRestoreProvider; 1] = [&provider];
    let request = EnvRestoreRequest {
        reference: None,
        lanes: None,
        scopes: None,
        providers: &providers,
        key_provider: None,
        dry_run: true,
    };
    let _: Option<&str> = request.reference;
    let _: Option<&[String]> = request.lanes;
    let _: Option<&[String]> = request.scopes;
    let _: &[&dyn EnvRestoreProvider] = request.providers;
    let _: Option<&dyn checkpoint_integrity::envelope::KeyProvider> = request.key_provider;
    let _: bool = request.dry_run;
    assert_eq!(provider.name(), "process");
    assert_eq!(provider.scope(), "process");
    assert!(provider.can_write());

    let _: fn(
        &checkpoint_history::store::StoreReader,
        &EnvRestoreRequest<'_>,
    ) -> Result<EnvRestoreOutcome, CheckpointError> = restore_env;

    fn outcome_fields(outcome: EnvRestoreOutcome) {
        let _: checkpoint_history::store::Resolution = outcome.from;
        let _: checkpoint_format::records::CheckpointRecord = outcome.record;
        let _: JsonValue = outcome.capture;
        let _: checkpoint_history::lanes::PlanRestore = outcome.plan;
        let _: Vec<JsonValue> = outcome.notices;
        let _: Vec<checkpoint_history::lanes::PlanApply> = outcome.would_apply;
        let _: Vec<JsonValue> = outcome.deferred;
        let _: Vec<JsonValue> = outcome.applied;
        let _: Vec<JsonValue> = outcome.reported;
        let _: Vec<JsonValue> = outcome.skipped;
        let _: bool = outcome.executed;
    }
    let _: fn(EnvRestoreOutcome) = outcome_fields;
}

#[test]
fn provider_scope_is_an_independent_authority_fact() {
    let provider = Provider;
    assert_eq!(provider.name(), "process");
    assert_eq!(provider.scope(), "process");
    let patch = JsonObject::new();
    let receipt = provider.apply(&patch, provider.scope()).unwrap();
    assert_eq!(receipt.applied, 0);
    assert!(receipt.patch.is_empty());
    assert_eq!(receipt.note, None);
}

#[test]
fn dry_run_never_reads_keys_or_calls_providers_and_real_apply_is_exact() {
    let (_temp, store, key) = env_store(
        "dry-real",
        "process",
        "process",
        vec![RawEnvEntry::new("WAVE6_SECRET", "secret-value")],
    );
    let provider = CountingProvider {
        name: "process",
        scope: "process",
        calls: AtomicUsize::new(0),
    };
    let providers: [&dyn EnvRestoreProvider; 1] = [&provider];
    let dry = restore_env(
        &store,
        &EnvRestoreRequest {
            reference: None,
            lanes: None,
            scopes: None,
            providers: &providers,
            key_provider: None,
            dry_run: true,
        },
    )
    .unwrap();
    assert!(!dry.executed);
    assert_eq!(dry.would_apply.len(), 1);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);

    let no_key = restore_env(
        &store,
        &EnvRestoreRequest {
            reference: None,
            lanes: None,
            scopes: None,
            providers: &providers,
            key_provider: None,
            dry_run: false,
        },
    )
    .err()
    .expect("selected sealed entry needs a key");
    assert_eq!(no_key.code, "env/no-key-provider");
    assert_eq!(no_key.kind, checkpoint_format::ErrorKind::Refusal);
    assert_eq!(
        no_key.message,
        "sealing ENV values requires a KeyProvider with getKey({keyId, keyVersion})"
    );
    assert_eq!(
        no_key.detail,
        JsonObject::from([
            ("entry", JsonValue::from("WAVE6_SECRET")),
            ("scope", JsonValue::from("process")),
        ])
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);

    let real = restore_env(
        &store,
        &EnvRestoreRequest {
            reference: None,
            lanes: None,
            scopes: None,
            providers: &providers,
            key_provider: Some(&key),
            dry_run: false,
        },
    )
    .unwrap();
    assert!(real.executed);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    let applied = real.applied[0].as_object().unwrap();
    assert_eq!(applied.get("applied"), Some(&JsonValue::Int(1)));
    assert_eq!(
        applied
            .get("patch")
            .and_then(JsonValue::as_object)
            .unwrap()
            .get("WAVE6_SECRET"),
        Some(&JsonValue::from("secret-value"))
    );
}

#[test]
fn report_only_empty_target_needs_no_key_and_scope_mismatch_refuses_before_apply() {
    let (_temp, store, _key) = env_store("report", "machine", "machine", Vec::new());
    let providers: [&dyn EnvRestoreProvider; 0] = [];
    let outcome = restore_env(
        &store,
        &EnvRestoreRequest {
            reference: None,
            lanes: None,
            scopes: None,
            providers: &providers,
            key_provider: None,
            dry_run: false,
        },
    )
    .unwrap();
    assert!(outcome.executed);
    assert_eq!(outcome.reported.len(), 1);

    let (_temp2, mismatch, _key2) = env_store("mismatch", "process", "shell", Vec::new());
    let provider = CountingProvider {
        name: "process",
        scope: "process",
        calls: AtomicUsize::new(0),
    };
    let providers: [&dyn EnvRestoreProvider; 1] = [&provider];
    let error = restore_env(
        &mismatch,
        &EnvRestoreRequest {
            reference: None,
            lanes: None,
            scopes: None,
            providers: &providers,
            key_provider: None,
            dry_run: false,
        },
    )
    .err()
    .expect("scope mismatch");
    assert_eq!(error.code, "env/provider-scope-mismatch");
    assert_eq!(
        error.message,
        "provider process is registered for process, not captured scope shell"
    );
    assert_eq!(
        error.detail.get("captured_scope"),
        Some(&JsonValue::from("shell"))
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn wrong_key_preflights_everything_before_zero_provider_calls() {
    let (_temp, store, _key) = env_store_many(
        "preflight",
        vec![
            EnvProviderSpec {
                id: "process".into(),
                scope: "process".into(),
                writable: true,
                available: true,
                note: None,
                entries: vec![RawEnvEntry::new("A", "one")],
            },
            EnvProviderSpec {
                id: "shell".into(),
                scope: "shell".into(),
                writable: true,
                available: true,
                note: None,
                entries: vec![RawEnvEntry::new("B", "two")],
            },
        ],
    );
    let process = CountingProvider {
        name: "process",
        scope: "process",
        calls: AtomicUsize::new(0),
    };
    let shell = CountingProvider {
        name: "shell",
        scope: "shell",
        calls: AtomicUsize::new(0),
    };
    let providers: [&dyn EnvRestoreProvider; 2] = [&process, &shell];
    let wrong = StaticKeyProvider::new().insert("checkpoint-env", "1", &[9_u8; 32]);
    let error = restore_env(
        &store,
        &EnvRestoreRequest {
            reference: None,
            lanes: None,
            scopes: None,
            providers: &providers,
            key_provider: Some(&wrong),
            dry_run: false,
        },
    )
    .err()
    .unwrap();
    assert_eq!(error.code, "env/unopenable-entries");
    assert_eq!(
        error
            .detail
            .get("failures")
            .and_then(JsonValue::as_array)
            .unwrap()
            .len(),
        2
    );
    assert_eq!(process.calls.load(Ordering::SeqCst), 0);
    assert_eq!(shell.calls.load(Ordering::SeqCst), 0);
}

struct FailingProvider {
    calls: AtomicUsize,
}

impl EnvRestoreProvider for FailingProvider {
    fn name(&self) -> &str {
        "shell"
    }
    fn scope(&self) -> &str {
        "shell"
    }
    fn can_write(&self) -> bool {
        true
    }
    fn apply(&self, _patch: &JsonObject, _scope: &str) -> Result<EnvApplyOutcome, CheckpointError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(checkpoint_format::error::refusal(
            "env/provider-failed",
            "injected provider failure",
            JsonObject::new(),
        ))
    }
}

#[test]
fn providers_apply_in_payload_order_and_later_failure_does_not_fake_rollback() {
    let (_temp, store, key) = env_store_many(
        "partial",
        vec![
            EnvProviderSpec {
                id: "process".into(),
                scope: "process".into(),
                writable: true,
                available: true,
                note: None,
                entries: vec![RawEnvEntry::new("A", "one")],
            },
            EnvProviderSpec {
                id: "shell".into(),
                scope: "shell".into(),
                writable: true,
                available: true,
                note: None,
                entries: vec![RawEnvEntry::new("B", "two")],
            },
        ],
    );
    let process = CountingProvider {
        name: "process",
        scope: "process",
        calls: AtomicUsize::new(0),
    };
    let shell = FailingProvider {
        calls: AtomicUsize::new(0),
    };
    let providers: [&dyn EnvRestoreProvider; 2] = [&process, &shell];
    let error = restore_env(
        &store,
        &EnvRestoreRequest {
            reference: None,
            lanes: None,
            scopes: None,
            providers: &providers,
            key_provider: Some(&key),
            dry_run: false,
        },
    )
    .err()
    .unwrap();
    assert_eq!(error.code, "env/provider-failed");
    assert_eq!(process.calls.load(Ordering::SeqCst), 1);
    assert_eq!(shell.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn scope_selection_skips_without_key_and_lane_selection_can_be_empty() {
    let (_temp, store, _key) = env_store(
        "selection",
        "process",
        "process",
        vec![RawEnvEntry::new("A", "one")],
    );
    let provider = CountingProvider {
        name: "process",
        scope: "process",
        calls: AtomicUsize::new(0),
    };
    let providers: [&dyn EnvRestoreProvider; 1] = [&provider];
    let scopes = vec!["shell".to_string()];
    let skipped = restore_env(
        &store,
        &EnvRestoreRequest {
            reference: None,
            lanes: None,
            scopes: Some(&scopes),
            providers: &providers,
            key_provider: None,
            dry_run: false,
        },
    )
    .unwrap();
    assert_eq!(
        skipped.skipped[0].as_object().unwrap().get("reason"),
        Some(&JsonValue::from("scope-not-selected"))
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    let lanes = vec!["files".to_string()];
    let empty = restore_env(
        &store,
        &EnvRestoreRequest {
            reference: None,
            lanes: Some(&lanes),
            scopes: None,
            providers: &providers,
            key_provider: None,
            dry_run: false,
        },
    )
    .unwrap();
    assert!(empty.would_apply.is_empty());
    assert!(!empty.executed);
}

#[test]
fn named_head_movement_refuses_before_provider_effect_and_raw_record_has_no_witness() {
    let (temp, store, key) = env_store(
        "stale",
        "process",
        "process",
        vec![RawEnvEntry::new("A", "one")],
    );
    let original = store.resolve(Some("main")).unwrap().id;
    let second = mint_second_record(&temp.0, &key);
    let moving = MovingProvider {
        root: temp.0.clone(),
        target: second.clone(),
        calls: AtomicUsize::new(0),
    };
    let providers: [&dyn EnvRestoreProvider; 1] = [&moving];
    let error = restore_env(
        &store,
        &EnvRestoreRequest {
            reference: Some("main"),
            lanes: None,
            scopes: None,
            providers: &providers,
            key_provider: Some(&key),
            dry_run: false,
        },
    )
    .err()
    .expect("moved named head must stale-refuse");
    assert_eq!(error.code, "head/tip-moved");
    assert_eq!(error.detail.get("head"), Some(&JsonValue::from("main")));
    assert_eq!(
        error.detail.get("expected_tip"),
        Some(&JsonValue::from(original.as_str()))
    );
    assert_eq!(
        error.detail.get("actual_tip"),
        Some(&JsonValue::from(second.as_str()))
    );
    assert_eq!(moving.calls.load(Ordering::SeqCst), 0);

    let stable = CountingProvider {
        name: "process",
        scope: "process",
        calls: AtomicUsize::new(0),
    };
    let providers: [&dyn EnvRestoreProvider; 1] = [&stable];
    let outcome = restore_env(
        &store,
        &EnvRestoreRequest {
            reference: Some(&original),
            lanes: None,
            scopes: None,
            providers: &providers,
            key_provider: Some(&key),
            dry_run: false,
        },
    )
    .unwrap();
    assert!(outcome.executed);
    assert_eq!(outcome.from.head, None);
    assert_eq!(stable.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn unavailable_and_read_only_providers_keep_payload_order_without_effects() {
    let (_temp, store, _key) = env_store(
        "unavailable",
        "process",
        "process",
        vec![RawEnvEntry::new("A", "one")],
    );
    let no_providers: [&dyn EnvRestoreProvider; 0] = [];
    let unavailable = restore_env(
        &store,
        &EnvRestoreRequest {
            reference: None,
            lanes: None,
            scopes: None,
            providers: &no_providers,
            key_provider: None,
            dry_run: false,
        },
    )
    .unwrap();
    assert_eq!(unavailable.skipped.len(), 1);
    assert_eq!(
        unavailable.skipped[0].as_object().unwrap().get("reason"),
        Some(&JsonValue::from(
            "no live provider registered for this capture"
        ))
    );

    let read_only = ReadOnlyProvider;
    let providers: [&dyn EnvRestoreProvider; 1] = [&read_only];
    let reported = restore_env(
        &store,
        &EnvRestoreRequest {
            reference: None,
            lanes: None,
            scopes: None,
            providers: &providers,
            key_provider: None,
            dry_run: false,
        },
    )
    .unwrap();
    assert_eq!(reported.reported.len(), 1);
    assert_eq!(
        reported.reported[0].as_object().unwrap().get("reason"),
        Some(&JsonValue::from(
            "provider declares itself read-only on this machine"
        ))
    );
}

#[test]
fn deleted_named_head_and_duplicate_provider_selection_are_exact_before_effects() {
    let (temp, store, key) = env_store(
        "deleted-head",
        "process",
        "process",
        vec![RawEnvEntry::new("A", "one")],
    );
    let expected = store.resolve(Some("main")).unwrap().id;
    let deleting = DeletingProvider {
        root: temp.0.clone(),
        calls: AtomicUsize::new(0),
    };
    let providers: [&dyn EnvRestoreProvider; 1] = [&deleting];
    let error = restore_env(
        &store,
        &EnvRestoreRequest {
            reference: Some("main"),
            lanes: None,
            scopes: None,
            providers: &providers,
            key_provider: Some(&key),
            dry_run: false,
        },
    )
    .err()
    .unwrap();
    assert_eq!(error.code, "head/tip-moved");
    assert_eq!(
        error.detail.get("expected_tip"),
        Some(&JsonValue::from(expected.as_str()))
    );
    assert_eq!(error.detail.get("actual_tip"), Some(&JsonValue::Null));
    assert_eq!(deleting.calls.load(Ordering::SeqCst), 0);

    let (_temp2, duplicate_store, _key2) = env_store(
        "duplicate",
        "process",
        "process",
        vec![RawEnvEntry::new("A", "one")],
    );
    let writable = CountingProvider {
        name: "process",
        scope: "process",
        calls: AtomicUsize::new(0),
    };
    let read_only = ReadOnlyProvider;
    let duplicates: [&dyn EnvRestoreProvider; 2] = [&writable, &read_only];
    let outcome = restore_env(
        &duplicate_store,
        &EnvRestoreRequest {
            reference: None,
            lanes: None,
            scopes: None,
            providers: &duplicates,
            key_provider: None,
            dry_run: false,
        },
    )
    .unwrap();
    assert_eq!(outcome.reported.len(), 1);
    assert!(outcome.applied.is_empty());
    assert_eq!(writable.calls.load(Ordering::SeqCst), 0);
}
