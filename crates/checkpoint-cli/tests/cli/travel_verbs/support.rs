use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_format::JsonValue;
use checkpoint_store::{checkpoint, init_store, CheckpointArgs, Publisher};

const BIN: &str = env!("CARGO_BIN_EXE_ckpt");
pub(super) const FIXED_MS: u64 = 1_787_000_000_000;

pub(super) struct TempDir(pub(super) PathBuf);

impl TempDir {
    pub(super) fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "ckpt-cli-travel-{tag}-{}-{}-{}",
            std::process::id(),
            {
                // The clock alone is not unique (a coarse Windows timer gives two
                // parallel tests the same reading); this counter is.
                static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            },
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir(&path).expect("tempdir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

pub(super) fn direct_store(tag: &str) -> (TempDir, PathBuf, PathBuf) {
    let temp = TempDir::new(tag);
    let cwd = temp.0.join("box");
    let store = cwd.join("store");
    std::fs::create_dir_all(&cwd).unwrap();
    init_store(&store, "travel-direct", "travel-direct", || FIXED_MS).unwrap();
    (temp, cwd, store)
}

pub(super) fn direct_save(
    store: &Path,
    tag: &str,
    lane: &str,
    payload: JsonValue,
) -> checkpoint_store::CheckpointReceipt {
    checkpoint(
        &Publisher::open(store).unwrap(),
        "travel-direct",
        "travel-direct",
        || FIXED_MS,
        &CheckpointArgs {
            lanes: vec![(lane.to_string(), payload)],
            producer_app: "checkpoint",
            producer_version: "0.0.0",
            ts: tag,
            parent: None,
            head: None,
            promote: false,
            source_tree: None,
            message: None,
        },
    )
    .unwrap()
}

pub(super) fn simple_payload(tag: &str) -> JsonValue {
    JsonValue::Object(checkpoint_format::JsonObject::from([(
        "entries",
        JsonValue::Array(vec![JsonValue::Object(
            checkpoint_format::JsonObject::from([
                ("path", JsonValue::from(tag)),
                ("kind", JsonValue::from("link")),
                ("target", JsonValue::from("to")),
            ]),
        )]),
    )]))
}

pub(super) struct Outcome {
    pub(super) code: i32,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

fn execute(program: &Path, cwd: &Path, args: &[&str]) -> Outcome {
    let output = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("CHECKPOINT_RS_BUDGET_OVERRIDES")
        .output()
        .expect("run CLI");
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub(super) fn run(cwd: &Path, args: &[&str]) -> Outcome {
    execute(Path::new(BIN), cwd, args)
}

pub(super) struct World {
    _temp: TempDir,
    pub(super) cwd: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct MutableBytes {
    pub(super) heads: BTreeMap<String, Vec<u8>>,
    pub(super) current: Option<Vec<u8>>,
    pub(super) journal: Vec<u8>,
    pub(super) records: BTreeMap<String, Vec<u8>>,
    pub(super) objects: BTreeMap<String, Vec<u8>>,
}

pub(super) fn tree_bytes(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, at: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(at).expect("tree bytes dir") {
            let entry = entry.expect("tree bytes entry");
            if entry.file_type().expect("tree bytes type").is_dir() {
                walk(base, &entry.path(), out);
            } else {
                out.insert(
                    entry
                        .path()
                        .strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    std::fs::read(entry.path()).expect("tree bytes file"),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

impl World {
    pub(super) fn new(tag: &str) -> Self {
        let temp = TempDir::new(tag);
        let cwd = temp.0.join("box");
        std::fs::create_dir_all(cwd.join("work")).expect("work");
        std::fs::write(cwd.join("work/one.txt"), b"one\n").expect("fixture");
        let init = run(&cwd, &["init", "--project", "travel-verbs"]);
        assert_eq!(init.code, 0, "{}", init.stderr);
        let save = run(
            &cwd,
            &[
                "save",
                "--files",
                "--root",
                "./work",
                "--store",
                ".checkpoints",
            ],
        );
        assert_eq!(save.code, 0, "{}", save.stderr);
        Self { _temp: temp, cwd }
    }

    pub(super) fn run(&self, args: &[&str]) -> Outcome {
        run(&self.cwd, args)
    }

    pub(super) fn json(&self, args: &[&str]) -> JsonValue {
        let outcome = self.run(args);
        assert_eq!(outcome.code, 0, "{}", outcome.stderr);
        checkpoint_format::parse_json(outcome.stdout.trim()).expect("JSON output")
    }

    pub(super) fn head(&self, name: &str) -> Option<JsonValue> {
        self.json(&["heads", "--json"])
            .as_object()
            .and_then(|value| value.get("heads"))
            .and_then(JsonValue::as_array)
            .and_then(|heads| {
                heads.iter().find(|head| {
                    head.as_object()
                        .and_then(|value| value.get("name"))
                        .and_then(JsonValue::as_str)
                        == Some(name)
                })
            })
            .cloned()
    }

    pub(super) fn current(&self) -> Option<String> {
        self.json(&["heads", "--json"])
            .as_object()
            .and_then(|value| value.get("current"))
            .and_then(JsonValue::as_str)
            .map(str::to_string)
    }

    pub(super) fn journal_rows(&self) -> Vec<JsonValue> {
        let text =
            std::fs::read_to_string(self.cwd.join(".checkpoints/journal.jsonl")).expect("journal");
        text.lines()
            .map(|line| checkpoint_format::parse_json(line).expect("journal row"))
            .collect()
    }

    pub(super) fn mutable_bytes(&self) -> MutableBytes {
        let heads_dir = self.cwd.join(".checkpoints/heads");
        let mut heads = BTreeMap::new();
        for entry in std::fs::read_dir(heads_dir).expect("heads dir") {
            let entry = entry.expect("head entry");
            heads.insert(
                entry.file_name().to_string_lossy().into_owned(),
                std::fs::read(entry.path()).expect("head bytes"),
            );
        }
        MutableBytes {
            heads,
            current: std::fs::read(self.cwd.join(".checkpoints/current-head.json")).ok(),
            journal: std::fs::read(self.cwd.join(".checkpoints/journal.jsonl"))
                .expect("journal bytes"),
            records: tree_bytes(&self.cwd.join(".checkpoints/records")),
            objects: tree_bytes(&self.cwd.join(".checkpoints/objects")),
        }
    }

    pub(super) fn append_journal(&self, row: &JsonValue) {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(self.cwd.join(".checkpoints/journal.jsonl"))
            .expect("open journal");
        writeln!(
            file,
            "{}",
            checkpoint_format::canonicalize(row).expect("canonical row")
        )
        .expect("append journal");
    }
}
