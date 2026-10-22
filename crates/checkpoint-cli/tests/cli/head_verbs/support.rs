use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_format::JsonValue;

pub(super) const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

pub(super) struct TempDir(pub(super) PathBuf);

impl TempDir {
    pub(super) fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "ckpt-cli-head-{tag}-{}-{}-{}",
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
        TempDir(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) struct Outcome {
    pub(super) code: i32,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

pub(super) fn run(cwd: &Path, args: &[&str]) -> Outcome {
    let output = Command::new(BIN)
        .args(args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("CHECKPOINT_RS_BUDGET_OVERRIDES")
        .output()
        .expect("run ckpt");
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub(super) fn run_js(cwd: &Path, args: &[&str]) -> Outcome {
    let script = js_oracle("bin/checkpoint.mjs");
    assert!(
        script.is_file(),
        "frozen JS CLI missing: {}",
        script.display()
    );
    let output = Command::new("node")
        .arg(script)
        .args(args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_ENV_KEY")
        .output()
        .expect("Node is mandatory for fork differential");
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub(super) fn run_crash(cwd: &Path, seam: &str, args: &[&str]) -> Outcome {
    let output = Command::new(BIN)
        .args(args)
        .current_dir(cwd)
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", seam)
        .env_remove("CHECKPOINT_ENV_KEY")
        .output()
        .expect("run crash seam");
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub(super) fn durable_head_fact(value: Option<&JsonValue>) -> JsonValue {
    let Some(head) = value.and_then(JsonValue::as_object) else {
        return JsonValue::Null;
    };
    JsonValue::Object(checkpoint_format::JsonObject::from([
        ("name", head.get("name").cloned().unwrap_or(JsonValue::Null)),
        (
            "checkpoint_id",
            head.get("checkpoint_id")
                .cloned()
                .unwrap_or(JsonValue::Null),
        ),
        (
            "promoted",
            head.get("promoted").cloned().unwrap_or(JsonValue::Null),
        ),
        (
            "forked_from",
            head.get("forked_from").cloned().unwrap_or(JsonValue::Null),
        ),
        (
            "previous_checkpoint_id",
            head.get("previous_checkpoint_id")
                .cloned()
                .unwrap_or(JsonValue::Null),
        ),
        (
            "last_move_reason",
            head.get("last_move_reason")
                .cloned()
                .unwrap_or(JsonValue::Null),
        ),
    ]))
}

pub(super) fn fork_journal_fact(text: &str) -> JsonValue {
    let row_value = text
        .lines()
        .filter_map(|line| checkpoint_format::parse_json(line).ok())
        .find(|row| {
            row.as_object()
                .and_then(|value| value.get("command"))
                .and_then(JsonValue::as_str)
                == Some("fork")
        })
        .expect("fork journal row");
    let row = row_value.as_object().unwrap();
    let snapshot = |key: &str| row.get(key).and_then(JsonValue::as_object).unwrap();
    let before = snapshot("inverse");
    let after = snapshot("forward");
    let before_side = before
        .get("heads")
        .and_then(JsonValue::as_object)
        .and_then(|heads| heads.get("side"));
    let after_side = after
        .get("heads")
        .and_then(JsonValue::as_object)
        .and_then(|heads| heads.get("side"));
    JsonValue::Object(checkpoint_format::JsonObject::from([
        ("command", row.get("command").cloned().unwrap()),
        ("summary", row.get("summary").cloned().unwrap()),
        (
            "inverse_current",
            before.get("current").cloned().unwrap_or(JsonValue::Null),
        ),
        ("inverse_side", durable_head_fact(before_side)),
        (
            "forward_current",
            after.get("current").cloned().unwrap_or(JsonValue::Null),
        ),
        ("forward_side", durable_head_fact(after_side)),
    ]))
}

pub(super) struct World {
    _temp: TempDir,
    pub(super) cwd: PathBuf,
}

impl World {
    pub(super) fn new(tag: &str) -> Self {
        let temp = TempDir::new(tag);
        let cwd = temp.0.join("box");
        let root = cwd.join("work");
        std::fs::create_dir_all(&root).expect("work");
        std::fs::write(root.join("one.txt"), b"one\n").expect("fixture");
        let init = run(&cwd, &["init", "--project", "head-verbs"]);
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
        World { _temp: temp, cwd }
    }

    pub(super) fn json(&self, args: &[&str]) -> JsonValue {
        let out = run(&self.cwd, args);
        assert_eq!(out.code, 0, "{}", out.stderr);
        checkpoint_format::parse_json(out.stdout.trim()).expect("JSON output")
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
}

/// The retired JS engine, reached only by `#[ignore]`d differential tests.
fn js_oracle(rel: &str) -> std::path::PathBuf {
    let dir = std::env::var_os("CHECKPOINT_JS_ORACLE")
        .expect("set CHECKPOINT_JS_ORACLE to the retired JS checkpoint-engine package directory");
    std::path::PathBuf::from(dir).join(rel)
}
