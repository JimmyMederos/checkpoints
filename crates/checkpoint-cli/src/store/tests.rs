use super::*;
use checkpoint_format::{stamp_config, stringify_json};

/// A temp dir removed on drop (tests unwind on failure, so Drop runs).
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let path = std::env::temp_dir().join(format!(
            "checkpoint-cli-store-test-{tag}-{}-{}-{}",
            std::process::id(),
            {
                // The clock alone is not unique (a coarse Windows timer gives two
                // parallel tests the same reading); this counter is.
                static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            },
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir(&path).unwrap();
        TempDir(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        checkpoint_testdir::remove_tree(&self.0).ok();
    }
}

/// Mint a valid store.json (integrity-stamped, schema 1.0) whose bytes
/// are inflated to `pad` size by an unknown key — decode_config tolerates
/// unknown keys exactly as the ECMAScript `JSON.parse` read does.
fn mint_store(pad: usize) -> TempDir {
    let dir = TempDir::new("mint");
    let mut config = JsonObject::from([
        ("schema_version", JsonValue::from("1.0")),
        ("record_schema_version", JsonValue::from("1.0")),
        ("project_id", JsonValue::from("probe/project")),
        ("root_id", JsonValue::from("probe/project")),
        ("created_at", JsonValue::from("2026-08-21T00:00:00.000Z")),
    ]);
    if pad > 0 {
        config.set("probe_pad", JsonValue::from("c".repeat(pad)));
    }
    let stamped = stamp_config(&config).unwrap();
    let text = stringify_json(&JsonValue::Object(stamped)).unwrap();
    std::fs::write(dir.0.join(STORE_FILE), text).unwrap();
    dir
}

fn flags_for(store: &TempDir) -> ParsedArgs {
    crate::args::parse_args(&[
        "verify".to_string(),
        "--store".to_string(),
        store.0.to_string_lossy().into_owned(),
    ])
    .unwrap()
}

/// regression: a valid store.json ABOVE the old PROPOSED 1 MiB
/// default but within the calibrated 4 MiB bound opens fine under
/// defaults. An earlier implementation read such a config whole
/// — it must not be unopenable here.
#[test]
fn config_above_old_default_within_calibrated_bound_opens() {
    let old_default = 1024 * 1024;
    let store = mint_store(old_default + 64 * 1024); // ~1.06 MiB padded
    let opened = resolve_store(&flags_for(&store)).unwrap();
    assert_eq!(opened.config.project_id(), Some("probe/project"));
}

/// regression: a valid store.json above the CALIBRATED 4 MiB bound
/// is refused — typed, cannot-tell class, naming the operator override
/// path (never damage, never a dead end).
#[test]
fn config_over_calibrated_bound_refuses_naming_the_override() {
    let calibrated = 4 * 1024 * 1024;
    let store = mint_store(calibrated + 1024);
    let err = match resolve_store(&flags_for(&store)) {
        Ok(_) => panic!("oversized config opened under defaults"),
        Err(err) => err,
    };
    let refusal = err
        .checkpoint()
        .expect("a typed refusal, not a raw io error");
    assert_eq!(refusal.code, "fs/budget-exceeded");
    assert!(
        refusal.message.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"),
        "{}",
        refusal.message
    );
    assert!(
        refusal.message.contains("store-config"),
        "{}",
        refusal.message
    );
}

/// regression: the same oversized config opens once the operator
/// raises the named role. The env var is process-global and racy under
/// parallel tests, so the explicit-policy door (`StoreFs::open_with_policy`)
/// is what this test exercises — `StoreFs::open` differs only in reading
/// that one variable.
#[test]
fn config_over_calibrated_bound_opens_under_operator_raised_budget() {
    let calibrated = 4 * 1024 * 1024;
    let store = mint_store(calibrated + 1024);
    let policy =
        checkpoint_history::BudgetPolicy::new().with_override("store-config", 8 * 1024 * 1024);
    let bytes = checkpoint_history::StoreFs::open_with_policy(&store.0, policy)
        .read_file(STORE_FILE, checkpoint_history::ByteBudget::STORE_CONFIG)
        .unwrap()
        .expect("present");
    assert!(bytes.len() > calibrated);
    let text = String::from_utf8(bytes).unwrap();
    let config = decode_config(&text, "probe").unwrap();
    assert_eq!(config.project_id(), Some("probe/project"));
}
