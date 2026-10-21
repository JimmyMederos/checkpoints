use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::{JsonObject, JsonValue};

pub(super) const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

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
    pub(super) stdout_bytes: Vec<u8>,
    pub(super) stderr_bytes: Vec<u8>,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

pub(super) type Runner = fn(&World, &[&str]) -> Outcome;

pub(super) fn rust(world: &World, args: &[&str]) -> Outcome {
    run(Path::new(BIN), &[], world, args, None)
}

pub(super) fn node(world: &World, args: &[&str]) -> Outcome {
    let script = js_oracle("bin/checkpoint.mjs");
    run(
        Path::new("node"),
        &[script.to_str().unwrap()],
        world,
        args,
        None,
    )
}

pub(super) fn rust_with_key_env(world: &World, args: &[&str], value: &str) -> Outcome {
    run(Path::new(BIN), &[], world, args, Some(value))
}

pub(super) fn node_with_key_env(world: &World, args: &[&str], value: &str) -> Outcome {
    let script = js_oracle("bin/checkpoint.mjs");
    run(
        Path::new("node"),
        &[script.to_str().unwrap()],
        world,
        args,
        Some(value),
    )
}

fn run(
    program: &Path,
    prefix: &[&str],
    world: &World,
    args: &[&str],
    key_env: Option<&str>,
) -> Outcome {
    let mut full = prefix.to_vec();
    full.extend(args);
    let mut command = Command::new(program);
    command
        .args(full)
        .current_dir(&world.root)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("CHECKPOINT_PAUSE_AT")
        .env_remove("CHECKPOINT_RS_PAUSE_AT");
    if let Some(value) = key_env {
        command.env("CHECKPOINT_ENV_KEY", value);
    }
    let output = command.output().unwrap();
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8(output.stdout.clone()).unwrap(),
        stderr: String::from_utf8(output.stderr.clone()).unwrap(),
        stdout_bytes: output.stdout,
        stderr_bytes: output.stderr,
    }
}

pub(super) fn init_args<'a>(world: &'a World, tail: &'a [&'a str]) -> Vec<&'a str> {
    let mut args = vec!["--store", world.store.to_str().unwrap()];
    args.extend_from_slice(tail);
    args
}

pub(super) fn normalized_json(outcome: &Outcome, store: &Path) -> String {
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(outcome.stderr.is_empty());
    assert!(outcome.stdout.ends_with('\n'));
    assert!(!outcome.stdout.ends_with("\n\n"));
    let value = checkpoint_format::parse_json(&outcome.stdout).unwrap();
    assert_eq!(
        outcome.stdout,
        format!("{}\n", checkpoint_cli::emit::pretty(&value).unwrap())
    );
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
        JsonValue::Object(config.clone()),
        checkpoint_format::parse_json(&std::fs::read_to_string(store.join("store.json")).unwrap())
            .unwrap()
    );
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
    assert!(store.is_absolute());
    format!(
        "{}\n",
        checkpoint_cli::emit::pretty(&JsonValue::Object(object)).unwrap()
    )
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
                    bytes = validate_and_normalize_config(&bytes);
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

fn validate_and_normalize_config(bytes: &[u8]) -> Vec<u8> {
    assert!(!bytes.ends_with(b"\n"));
    let text = std::str::from_utf8(bytes).unwrap();
    let value = checkpoint_format::parse_json(text).unwrap();
    assert_eq!(checkpoint_format::canonicalize(&value).unwrap(), text);
    let mut object = value.into_object().unwrap();
    let claimed = object.get("integrity").and_then(JsonValue::as_str).unwrap();
    let actual = checkpoint_format::hash_canonical(&JsonValue::Object(checkpoint_format::omit(
        &object,
        &["integrity"],
    )))
    .unwrap();
    assert_eq!(claimed, actual);
    let created = object
        .get("created_at")
        .and_then(JsonValue::as_str)
        .unwrap();
    let created_bytes = created.as_bytes();
    assert_eq!(created_bytes.len(), 24);
    for index in [4, 7] {
        assert_eq!(created_bytes[index], b'-');
    }
    assert_eq!(created_bytes[10], b'T');
    for index in [13, 16] {
        assert_eq!(created_bytes[index], b':');
    }
    assert_eq!(created_bytes[19], b'.');
    assert_eq!(created_bytes[23], b'Z');
    assert!(created_bytes
        .iter()
        .enumerate()
        .all(
            |(index, byte)| matches!(index, 4 | 7 | 10 | 13 | 16 | 19 | 23)
                || byte.is_ascii_digit()
        ));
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
    let salt = kdf.get("salt").and_then(JsonValue::as_str).unwrap();
    assert_eq!(salt.len(), 24);
    assert!(salt.ends_with("=="));
    assert!(salt[..22]
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/')));
    assert_eq!(checkpoint_integrity::b64::decode_lenient(salt).len(), 16);
    object.set("created_at", JsonValue::from("2000-01-01T00:00:00.000Z"));
    kdf.set("salt", JsonValue::from("AAAAAAAAAAAAAAAAAAAAAA=="));
    settings.set("env_key_kdf", JsonValue::Object(kdf));
    object.set("settings", JsonValue::Object(settings));
    checkpoint_format::canonicalize(&JsonValue::Object(
        checkpoint_format::config::stamp_config(&object).unwrap(),
    ))
    .unwrap()
    .into_bytes()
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

pub(super) fn assert_typed_refusal(
    outcome: &Outcome,
    code: &str,
    message: &str,
    expected_detail: &JsonObject,
) {
    assert_eq!(outcome.code, 1);
    assert!(outcome.stdout_bytes.is_empty());
    let header = format!("REFUSED [{code}] {message}\n");
    assert!(outcome.stderr.starts_with(&header), "{}", outcome.stderr);
    let detail = &outcome.stderr[header.len()..];
    if expected_detail.is_empty() {
        assert!(detail.is_empty());
    } else {
        let expected_value = JsonValue::Object(expected_detail.clone());
        assert_eq!(
            detail,
            format!(
                "{}\n",
                checkpoint_cli::emit::pretty(&expected_value).unwrap()
            )
        );
        assert_eq!(
            checkpoint_format::parse_json(detail).unwrap(),
            expected_value
        );
    }
    assert_eq!(outcome.stderr_bytes, outcome.stderr.as_bytes());
}

/// A refusal as a person sees it: `REFUSED [code] message`, at most one hint
/// line, no JSON blob, nothing on stdout. (`assert_typed_refusal` above pins
/// the retired JS engine's blob and serves only the ignored differential
/// tests.)
pub(super) fn assert_plain_refusal(outcome: &Outcome, code: &str, message: &str, exit: i32) {
    assert_eq!(outcome.code, exit, "{}", outcome.stderr);
    assert!(outcome.stdout_bytes.is_empty());
    let header = format!("REFUSED [{code}] {message}\n");
    assert!(outcome.stderr.starts_with(&header), "{}", outcome.stderr);
    let rest = &outcome.stderr[header.len()..];
    assert!(rest.is_empty() || (rest.starts_with("hint: ") && rest.lines().count() == 1));
    assert!(!outcome.stderr.contains('{'), "{}", outcome.stderr);
}

/// The same refusal under `--json`: the single envelope on stdout carries the
/// full detail the old stderr blob did.
pub(super) fn assert_envelope(
    outcome: &Outcome,
    code: &str,
    message: &str,
    exit: i32,
    expected_detail: &JsonObject,
) {
    assert_eq!(outcome.code, exit, "{}", outcome.stderr);
    let envelope = checkpoint_format::parse_json(&outcome.stdout).unwrap();
    let envelope = envelope.as_object().unwrap();
    assert_eq!(envelope.get("ok"), Some(&JsonValue::Bool(false)));
    assert_eq!(envelope.get("code"), Some(&JsonValue::from(code)));
    assert_eq!(envelope.get("message"), Some(&JsonValue::from(message)));
    assert_eq!(envelope.get("exit"), Some(&JsonValue::Int(i64::from(exit))));
    assert_eq!(
        envelope.get("details"),
        Some(&JsonValue::Object(expected_detail.clone()))
    );
}

/// The retired JS engine, reached only by `#[ignore]`d differential tests.
fn js_oracle(rel: &str) -> std::path::PathBuf {
    let dir = std::env::var_os("CHECKPOINT_JS_ORACLE")
        .expect("set CHECKPOINT_JS_ORACLE to the retired JS checkpoint-engine package directory");
    std::path::PathBuf::from(dir).join(rel)
}
