use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::{JsonObject, JsonValue};

pub(super) const BIN: &str = env!("CARGO_BIN_EXE_checkpoint-rs");

pub(super) struct World {
    pub(super) root: PathBuf,
    pub(super) store: PathBuf,
}

impl World {
    pub(super) fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir()
            .join(format!(
                "ckpt-init-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ))
            .join("project");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let store = root.join("store");
        Self { root, store }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.root.parent().expect("world has a generated parent"));
    }
}

#[derive(Debug)]
pub(super) struct Outcome {
    pub(super) code: i32,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

pub(super) type Runner = fn(&World, &[&str]) -> Outcome;

pub(super) fn rust(world: &World, args: &[&str]) -> Outcome {
    run(Path::new(BIN), &[], world, args)
}

pub(super) fn node(world: &World, args: &[&str]) -> Outcome {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../packages/checkpoint-engine/bin/checkpoint.mjs");
    run(Path::new("node"), &[script.to_str().unwrap()], world, args)
}

fn run(program: &Path, prefix: &[&str], world: &World, args: &[&str]) -> Outcome {
    let mut full = prefix.to_vec();
    full.extend(args);
    let output = Command::new(program)
        .args(full)
        .current_dir(&world.root)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("CHECKPOINT_PAUSE_AT")
        .env_remove("CHECKPOINT_RS_PAUSE_AT")
        .output()
        .unwrap();
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}

pub(super) fn init_args<'a>(world: &'a World, tail: &'a [&'a str]) -> Vec<&'a str> {
    let mut args = vec!["--store", world.store.to_str().unwrap()];
    args.extend_from_slice(tail);
    args
}

pub(super) fn normalized_json(outcome: &Outcome, store: &Path) -> JsonValue {
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(outcome.stderr.is_empty());
    assert!(outcome.stdout.ends_with('\n'));
    assert!(!outcome.stdout.ends_with("\n\n"));
    let value = checkpoint_format::parse_json(&outcome.stdout).unwrap();
    let mut object = value.into_object().unwrap();
    assert_eq!(object.keys().collect::<Vec<_>>(), ["store", "config"]);
    object.set("store", JsonValue::from("<STORE>"));
    let mut config = object
        .get("config")
        .cloned()
        .unwrap()
        .into_object()
        .unwrap();
    assert_eq!(
        config.keys().collect::<Vec<_>>(),
        [
            "created_at",
            "integrity",
            "lanes",
            "project_id",
            "record_schema_version",
            "root_id",
            "schema_version",
            "settings"
        ]
    );
    config.set("created_at", JsonValue::from("<CREATED_AT>"));
    config.set("integrity", JsonValue::from("<INTEGRITY>"));
    let mut settings = config
        .get("settings")
        .cloned()
        .unwrap()
        .into_object()
        .unwrap();
    let mut kdf = settings
        .get("env_key_kdf")
        .cloned()
        .unwrap()
        .into_object()
        .unwrap();
    kdf.set("salt", JsonValue::from("<SALT>"));
    settings.set("env_key_kdf", JsonValue::Object(kdf));
    config.set("settings", JsonValue::Object(settings));
    object.set("config", JsonValue::Object(config));
    assert_eq!(store.is_absolute(), true);
    JsonValue::Object(object)
}

pub(super) fn normalized_text(outcome: &Outcome, store: &Path) -> String {
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(outcome.stderr.is_empty());
    outcome.stdout.replace(store.to_str().unwrap(), "<STORE>")
}

pub(super) fn normalized_snapshot(root: &Path) -> Vec<(String, String, Vec<u8>)> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, String, Vec<u8>)>) {
        let mut entries = std::fs::read_dir(dir)
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                out.push((rel, "dir".into(), Vec::new()));
                walk(base, &path, out);
            } else if kind.is_file() {
                let mut bytes = std::fs::read(&path).unwrap();
                if rel == "store.json" {
                    assert!(!bytes.ends_with(b"\n"));
                    let value = checkpoint_format::parse_json(std::str::from_utf8(&bytes).unwrap())
                        .unwrap();
                    let mut object = value.into_object().unwrap();
                    object.set("created_at", JsonValue::from("<CREATED_AT>"));
                    object.set("integrity", JsonValue::from("<INTEGRITY>"));
                    let mut settings = object
                        .get("settings")
                        .cloned()
                        .unwrap()
                        .into_object()
                        .unwrap();
                    let mut kdf = settings
                        .get("env_key_kdf")
                        .cloned()
                        .unwrap()
                        .into_object()
                        .unwrap();
                    kdf.set("salt", JsonValue::from("<SALT>"));
                    settings.set("env_key_kdf", JsonValue::Object(kdf));
                    object.set("settings", JsonValue::Object(settings));
                    bytes = checkpoint_format::canonicalize(&JsonValue::Object(object))
                        .unwrap()
                        .into_bytes();
                }
                out.push((rel, "file".into(), bytes));
            } else {
                out.push((rel, "other".into(), Vec::new()));
            }
        }
    }
    if !root.exists() {
        return Vec::new();
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

pub(super) fn raw_snapshot(root: &Path) -> Vec<(String, String, Vec<u8>)> {
    if !root.exists() {
        Vec::new()
    } else {
        normalized_snapshot_without_config_changes(root)
    }
}

fn normalized_snapshot_without_config_changes(root: &Path) -> Vec<(String, String, Vec<u8>)> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, String, Vec<u8>)>) {
        let mut entries = std::fs::read_dir(dir)
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if entry.file_type().unwrap().is_dir() {
                out.push((rel, "dir".into(), Vec::new()));
                walk(base, &path, out);
            } else {
                out.push((rel, "file".into(), std::fs::read(path).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

pub(super) fn config(root: &Path) -> JsonObject {
    checkpoint_format::parse_json(&std::fs::read_to_string(root.join("store.json")).unwrap())
        .unwrap()
        .into_object()
        .unwrap()
}
