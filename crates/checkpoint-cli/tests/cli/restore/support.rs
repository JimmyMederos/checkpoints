use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_capture::CaptureRequest;
use checkpoint_format::JsonValue;
use checkpoint_integrity::envelope::StaticKeyProvider;
use checkpoint_store::lane_env::{EnvProviderSpec, RawEnvEntry};
use checkpoint_store::save::{save_journey, EnvJourneySpec, FilesJourneySpec, SaveJourney};
use checkpoint_store::{init_store, Publisher};

pub(super) const BIN: &str = env!("CARGO_BIN_EXE_ckpt");
pub(super) const KEY_B64: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";

pub(super) struct TempDir(pub PathBuf);

impl TempDir {
    pub(super) fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "checkpoint-cli-restore-{tag}-{}-{}-{}",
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
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) struct World {
    pub(super) temp: TempDir,
    pub(super) store: PathBuf,
}

pub(super) fn world(tag: &str) -> World {
    world_provider(tag, "process", "process")
}

pub(super) fn world_provider(tag: &str, provider: &str, scope: &str) -> World {
    world_with_lanes(tag, provider, scope, false)
}

pub(super) fn world_mixed(tag: &str) -> World {
    world_with_lanes(tag, "process", "process", true)
}

fn world_with_lanes(tag: &str, provider: &str, scope: &str, files: bool) -> World {
    let temp = TempDir::new(tag);
    let store = temp.0.join(".checkpoints");
    init_store(&store, "p", "p", || 1_767_225_600_000).unwrap();
    std::fs::write(temp.0.join("captured.txt"), b"captured\n").unwrap();
    let publisher = Publisher::open(&store).unwrap();
    let key = StaticKeyProvider::new().insert("checkpoint-env", "1", &[7_u8; 32]);
    let clock = || "2026-08-28T12:00:00.000Z".to_string();
    let mut journey = SaveJourney {
        publisher: &publisher,
        project_id: "p",
        root_id: "p",
        producer_app: "test",
        producer_version: "1",
        now: &clock,
        files: files.then(|| FilesJourneySpec {
            root_path: temp.0.clone(),
            request: CaptureRequest {
                store_root: Some(store.clone()),
                ..CaptureRequest::default()
            },
        }),
        env: Some(EnvJourneySpec {
            key_provider: Some(&key),
            key_id: JsonValue::from("checkpoint-env"),
            key_version: JsonValue::Int(1),
            capture_id: "capture-1".to_string(),
            exclude_names: Vec::new(),
            exclude_values: Vec::new(),
            providers: vec![EnvProviderSpec {
                id: provider.to_string(),
                scope: scope.to_string(),
                writable: true,
                available: true,
                note: None,
                entries: vec![RawEnvEntry::new("WAVE6_SECRET", "secret-value")],
            }],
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
    World { temp, store }
}

pub(super) fn clone_world(source: &World, tag: &str) -> World {
    fn copy_tree(source: &Path, target: &Path) {
        std::fs::create_dir_all(target).unwrap();
        for row in std::fs::read_dir(source).unwrap().map(Result::unwrap) {
            let destination = target.join(row.file_name());
            if row.file_type().unwrap().is_dir() {
                copy_tree(&row.path(), &destination);
            } else {
                std::fs::copy(row.path(), destination).unwrap();
            }
        }
    }

    let temp = TempDir::new(tag);
    let store = temp.0.join(".checkpoints");
    copy_tree(&source.store, &store);
    World { temp, store }
}

pub(super) fn head_id(world: &World) -> String {
    let text = std::fs::read_to_string(world.store.join("heads/main.json")).unwrap();
    checkpoint_format::parse_json(&text)
        .unwrap()
        .as_object()
        .unwrap()
        .get("checkpoint_id")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string()
}

pub(super) fn env_manifest_path(world: &World) -> PathBuf {
    let id = head_id(world);
    let record_text = std::fs::read_to_string(
        world
            .store
            .join("records")
            .join(&id[..2])
            .join(format!("{id}.json")),
    )
    .unwrap();
    let record = checkpoint_format::parse_json(&record_text).unwrap();
    let hash = record
        .as_object()
        .unwrap()
        .get("lanes")
        .and_then(JsonValue::as_object)
        .unwrap()
        .get("env")
        .and_then(JsonValue::as_object)
        .unwrap()
        .get("manifest_hash")
        .and_then(JsonValue::as_str)
        .unwrap();
    world.store.join("objects").join(&hash[..2]).join(hash)
}

pub(super) struct Outcome {
    pub(super) code: i32,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

pub(super) fn run(world: &World, args: &[&str], key: Option<&str>) -> Outcome {
    let mut command = Command::new(BIN);
    command
        .arg("--store")
        .arg(&world.store)
        .args(args)
        .current_dir(&world.temp.0)
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("CHECKPOINT_ENV_KEY");
    if let Some(key) = key {
        command.env("CHECKPOINT_ENV_KEY", key);
    }
    let output = command.output().unwrap();
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub(super) fn run_node(world: &World, args: &[&str], key: Option<&str>) -> Outcome {
    let cli = js_oracle("bin/checkpoint.mjs");
    let mut command = Command::new("node");
    command
        .arg(cli)
        .arg("--store")
        .arg(&world.store)
        .args(args)
        .current_dir(&world.temp.0)
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("CHECKPOINT_ENV_KEY");
    if let Some(key) = key {
        command.env("CHECKPOINT_ENV_KEY", key);
    }
    let output = command.output().unwrap();
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub(super) fn tree_bytes(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(base: &Path, path: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        let mut rows: Vec<_> = std::fs::read_dir(path)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        rows.sort_by_key(|row| row.file_name());
        for row in rows {
            if row.file_type().unwrap().is_dir() {
                walk(base, &row.path(), out);
            } else {
                out.push((
                    row.path()
                        .strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                    std::fs::read(row.path()).unwrap(),
                ));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

/// The retired JS engine, reached only by `#[ignore]`d differential tests.
fn js_oracle(rel: &str) -> std::path::PathBuf {
    let dir = std::env::var_os("CHECKPOINT_JS_ORACLE")
        .expect("set CHECKPOINT_JS_ORACLE to the retired JS checkpoint-engine package directory");
    std::path::PathBuf::from(dir).join(rel)
}
