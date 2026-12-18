//! Shared test support: temp dirs, store minting from checkpoint-format
//! primitives, fixture copies (READ-ONLY against the committed corpus — the
//! hash gate asserts it), and binary invocation.
//!
//! Compiled into each integration binary, so any one binary sees helpers the
//! other uses as dead code; the allowance is module-wide on purpose.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use checkpoint_format::records::{compute_id, compute_integrity};
use checkpoint_format::{canonicalize, sha256_hex, stamp_config, JsonObject, JsonValue};

/// The committed conformance corpus roots.
pub fn conformance_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("checkpoint-conformance")
}

pub fn fixtures_dir() -> PathBuf {
    conformance_dir().join("fixtures")
}

pub fn expected_dir() -> PathBuf {
    conformance_dir().join("expected")
}

pub fn fixture_names() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(fixtures_dir())
        .expect("fixtures dir")
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| fixtures_dir().join(name).is_dir())
        .collect();
    names.sort();
    names
}

/// A temporary directory removed on drop (tests unwind on failure, so Drop
/// runs).
#[derive(Debug)]
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(tag: &str) -> TempDir {
        // A process-wide counter, because the clock alone is not unique: two
        // tests starting in the same clock tick of a coarse (Windows) timer got
        // one directory and removed it from under each other.
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "checkpoint-salvage-test-{tag}-{}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir(&path).expect("create temp dir");
        TempDir { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.path);
    }
}

/// Recursively copy a directory tree (plain files and dirs — the corpus
/// carries nothing else).
pub fn copy_dir(source: &Path, dest: &Path) {
    std::fs::create_dir_all(dest).unwrap();
    for entry in std::fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target = dest.join(entry.file_name());
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// Hash every file under `dir` and return `relpath -> sha256`.
pub fn tree_hashes(dir: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in std::fs::read_dir(&current).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                stack.push(path);
            } else {
                let bytes = std::fs::read(&path).unwrap();
                out.push((
                    // The hash manifest spells paths with `/`.
                    path.strip_prefix(dir)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                    sha256_hex(&bytes),
                ));
            }
        }
    }
    out.sort();
    out
}

/// Assert the committed fixture matches `fixture-hashes.txt` exactly — the
/// read-only gate, run before and after every drill.
pub fn assert_fixture_hash_gate(fixture_name: &str) {
    let manifest = std::fs::read_to_string(conformance_dir().join("fixture-hashes.txt"))
        .expect("fixture-hashes.txt");
    let mut expected: Vec<(String, String)> = manifest
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let (hash, path) = line.split_once(' ').expect("hash gate line");
            (path.trim().to_string(), hash.trim().to_string())
        })
        .filter(|(path, _)| path.starts_with(&format!("{fixture_name}/")))
        .collect();
    expected.sort();
    let actual = tree_hashes(&fixtures_dir().join(fixture_name));
    assert_eq!(
        actual.len(),
        expected.len(),
        "fixture {fixture_name} file count drifted from fixture-hashes.txt"
    );
    for ((path, hash), (expected_path, expected_hash)) in actual.iter().zip(expected.iter()) {
        let expected_rel = expected_path
            .strip_prefix(&format!("{fixture_name}/"))
            .expect("gate path carries the fixture prefix");
        assert_eq!(path, expected_rel, "fixture {fixture_name} path drift");
        assert_eq!(
            hash, expected_hash,
            "fixture {fixture_name} file {path} content drift — the corpus must be byte-untouched"
        );
    }
}

/// Load an expected doc as a parsed JSON value.
pub fn expected_doc(fixture_name: &str) -> JsonValue {
    let text = std::fs::read_to_string(expected_dir().join(format!("{fixture_name}.json")))
        .expect("expected doc");
    checkpoint_format::parse_json(&text).expect("expected doc parses")
}

/// Run the real binary against `store` (optionally with `--dest`), returning
/// (exit code, parsed stdout JSON).
pub fn run_binary(store: &Path, dest: Option<&Path>) -> (i32, JsonValue) {
    run_binary_with(store, dest, &[], &[])
}

/// [`run_binary`] with extra CLI args and extra environment — the
/// operator override surfaces (`--budget role=bytes`,
/// `CHECKPOINT_RS_BUDGET_OVERRIDES`) are exercised through the real binary.
pub fn run_binary_with(
    store: &Path,
    dest: Option<&Path>,
    extra_args: &[&str],
    env: &[(&str, &str)],
) -> (i32, JsonValue) {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_checkpoint-salvage"));
    command.arg(store);
    if let Some(dest) = dest {
        command.arg("--dest").arg(dest);
    }
    for arg in extra_args {
        command.arg(arg);
    }
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().expect("run checkpoint-salvage");
    let stdout = String::from_utf8(output.stdout).expect("stdout is utf8");
    let code = output.status.code().unwrap_or(-1);
    let json = checkpoint_format::parse_json(&stdout)
        .unwrap_or_else(|e| panic!("report JSON does not parse: {e}\nstdout: {stdout}"));
    (code, json)
}

// ---------------------------------------------------------------------------
// Store minting (hostile tests build their own stores from format
// primitives — no engine crate involved here either).
// ---------------------------------------------------------------------------

/// Mint an authentic record object (the `RecordStore.mint` pipeline minus
/// store I/O: draft → id → short_serial → integrity).
pub fn mint_record(ts: &str, parents: Vec<&str>, lanes: JsonObject) -> JsonObject {
    let mut draft = JsonObject::from([
        ("schema_version", JsonValue::from("1.0")),
        ("project_id", JsonValue::from("test/project")),
        ("root_id", JsonValue::from("test/root")),
        (
            "producer",
            JsonValue::Object(JsonObject::from([
                ("app", JsonValue::from("checkpoint-salvage-test")),
                ("version", JsonValue::from("0.0.0")),
            ])),
        ),
        ("ts", JsonValue::from(ts)),
        (
            "parents",
            JsonValue::Array(parents.into_iter().map(JsonValue::from).collect()),
        ),
        ("timeline_id", JsonValue::from("default")),
        ("lanes", JsonValue::Object(lanes)),
    ]);
    let id = compute_id(&draft).unwrap();
    draft.set("id", JsonValue::from(id.as_str()));
    draft.set("short_serial", JsonValue::from(&id.as_str()[..8]));
    let integrity = compute_integrity(&draft).unwrap();
    draft.set("integrity", JsonValue::from(integrity.as_str()));
    draft
}

pub fn record_id(record: &JsonObject) -> String {
    record.get("id").unwrap().as_str().unwrap().to_string()
}

/// A files-lane manifest blob: canonical bytes of `{lane, codec_version,
/// payload}`, returning (manifest_hash, blob_bytes).
pub fn mint_files_manifest(entries: JsonValue) -> (String, Vec<u8>) {
    let manifest = JsonValue::Object(JsonObject::from([
        ("lane", JsonValue::from("files")),
        ("codec_version", JsonValue::Int(1)),
        ("payload", entries),
    ]));
    let bytes = canonicalize(&manifest).unwrap().into_bytes();
    (sha256_hex(&bytes), bytes)
}

/// Write a store member into `root` (test-side plain fs; the tool under
/// test reads through containment).
pub fn write_member(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

pub fn write_record(root: &Path, record: &JsonObject) {
    let id = record_id(record);
    let text = canonicalize(&JsonValue::Object(record.clone())).unwrap();
    write_member(
        root,
        &format!("records/{}/{}.json", &id[..2], id),
        text.as_bytes(),
    );
}

pub fn write_blob(root: &Path, bytes: &[u8]) -> String {
    let hash = sha256_hex(bytes);
    write_member(root, &format!("objects/{}/{}", &hash[..2], hash), bytes);
    hash
}

pub fn write_head(root: &Path, name: &str, checkpoint_id: &str, promoted: bool) {
    let head = JsonObject::from([
        ("name", JsonValue::from(name)),
        ("checkpoint_id", JsonValue::from(checkpoint_id)),
        ("promoted", JsonValue::from(promoted)),
        ("forked_from", JsonValue::Null),
        ("created_at", JsonValue::from("2026-01-05T00:00:00.000Z")),
        ("updated_at", JsonValue::from("2026-01-05T00:00:00.000Z")),
    ]);
    let text = canonicalize(&JsonValue::Object(head)).unwrap();
    write_member(root, &format!("heads/{name}.json"), text.as_bytes());
}

pub fn write_current_head(root: &Path, name: &str) {
    let current = JsonObject::from([
        ("name", JsonValue::from(name)),
        ("updated_at", JsonValue::from("2026-01-05T00:00:00.000Z")),
    ]);
    let text = canonicalize(&JsonValue::Object(current)).unwrap();
    write_member(root, "current-head.json", text.as_bytes());
}

pub fn write_config(root: &Path) {
    let config = JsonObject::from([
        ("schema_version", JsonValue::from("1.0")),
        ("record_schema_version", JsonValue::from("1.0")),
        ("project_id", JsonValue::from("test/project")),
        ("root_id", JsonValue::from("test/root")),
        (
            "settings",
            JsonValue::Object(JsonObject::from([(
                "env_key_kdf",
                JsonValue::Object(JsonObject::from([
                    ("algorithm", JsonValue::from("scrypt")),
                    ("salt", JsonValue::from("AAAAAAAAAAAAAAAAAAAAAA==")),
                ])),
            )])),
        ),
    ]);
    let stamped = stamp_config(&config).unwrap();
    let text = canonicalize(&JsonValue::Object(stamped)).unwrap();
    write_member(root, "store.json", text.as_bytes());
}

pub fn write_journal(root: &Path, rows: &[JsonObject]) {
    let mut text = String::new();
    for row in rows {
        text.push_str(&canonicalize(&JsonValue::Object(row.clone())).unwrap());
        text.push('\n');
    }
    write_member(root, "journal.jsonl", text.as_bytes());
}

/// A journal command row carrying both snapshots for `name` at `id`.
pub fn journal_row(seq: i64, name: &str, id: &str) -> JsonObject {
    let head_state = JsonValue::Object(JsonObject::from([(
        name,
        JsonValue::Object(JsonObject::from([
            ("checkpoint_id", JsonValue::from(id)),
            ("promoted", JsonValue::Bool(false)),
        ])),
    )]));
    JsonObject::from([
        ("seq", JsonValue::Int(seq)),
        ("ts", JsonValue::from("2026-01-05T00:00:00.000Z")),
        ("kind", JsonValue::from("command")),
        ("command", JsonValue::from("checkpoint")),
        ("summary", JsonValue::from("test checkpoint")),
        (
            "inverse",
            JsonValue::Object(JsonObject::from([("heads", head_state.clone())])),
        ),
        (
            "forward",
            JsonValue::Object(JsonObject::from([("heads", head_state)])),
        ),
    ])
}

/// A minimal intact store: config, one blob, one record (files lane), head
/// main, current-head, one journal row.
pub fn mint_store(root: &Path) -> (String, String) {
    write_config(root);
    let content_hash = write_blob(root, b"hello hostile world\n");
    let (manifest_hash, manifest_bytes) =
        mint_files_manifest(JsonValue::Object(JsonObject::from([
            ("captured_at", JsonValue::from("2026-01-05T00:00:00.000Z")),
            (
                "entries",
                JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
                    ("path", JsonValue::from("hello.txt")),
                    ("kind", JsonValue::from("file")),
                    ("hash", JsonValue::from(content_hash.clone())),
                    ("size", JsonValue::Int(20)),
                ]))]),
            ),
        ])));
    write_member(
        root,
        &format!("objects/{}/{}", &manifest_hash[..2], manifest_hash),
        &manifest_bytes,
    );
    let record = mint_record(
        "2026-01-05T00:00:00.000Z",
        vec![],
        JsonObject::from([(
            "files",
            JsonValue::Object(JsonObject::from([
                ("codec_version", JsonValue::Int(1)),
                ("manifest_hash", JsonValue::from(manifest_hash)),
            ])),
        )]),
    );
    let id = record_id(&record);
    write_record(root, &record);
    write_head(root, "main", &id, false);
    write_current_head(root, "main");
    write_journal(root, &[journal_row(1, "main", &id)]);
    (id, content_hash)
}
