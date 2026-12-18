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
        let _ = checkpoint_testdir::remove_tree(
            self.root.parent().expect("world has a generated parent"),
        );
    }
}

#[derive(Debug)]
pub(super) struct Outcome {
    pub(super) code: i32,
    pub(super) stdout_bytes: Vec<u8>,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

pub(super) fn rust(world: &World, args: &[&str]) -> Outcome {
    run(Path::new(BIN), &[], world, args, None)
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
    }
}

pub(super) fn init_args<'a>(world: &'a World, tail: &'a [&'a str]) -> Vec<&'a str> {
    let mut args = vec!["--store", world.store.to_str().unwrap()];
    args.extend_from_slice(tail);
    args
}

pub(super) fn config(root: &Path) -> JsonObject {
    checkpoint_format::parse_json(&std::fs::read_to_string(root.join("store.json")).unwrap())
        .unwrap()
        .into_object()
        .unwrap()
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
