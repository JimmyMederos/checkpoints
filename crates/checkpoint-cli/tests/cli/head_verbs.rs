use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_format::JsonValue;

use super::support::copy_dir;

const BIN: &str = env!("CARGO_BIN_EXE_checkpoint-rs");

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "ckpt-cli-head-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("tempdir");
        TempDir(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

fn run(cwd: &Path, args: &[&str]) -> Outcome {
    let output = Command::new(BIN)
        .args(args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("CHECKPOINT_RS_BUDGET_OVERRIDES")
        .output()
        .expect("run checkpoint-rs");
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn run_js(cwd: &Path, args: &[&str]) -> Outcome {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("packages/checkpoint-engine/bin/checkpoint.mjs");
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

fn run_crash(cwd: &Path, seam: &str, args: &[&str]) -> Outcome {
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

fn durable_head_fact(value: Option<&JsonValue>) -> JsonValue {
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

fn fork_journal_fact(text: &str) -> JsonValue {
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

struct World {
    _temp: TempDir,
    cwd: PathBuf,
}

impl World {
    fn new(tag: &str) -> Self {
        let temp = TempDir::new(tag);
        let cwd = temp.0.join("box");
        let root = cwd.join("work");
        std::fs::create_dir_all(&root).expect("work");
        std::fs::write(root.join("one.txt"), b"one\n").expect("fixture");
        let init = run(&cwd, &["init", "--project", "head-verbs"]);
        assert_eq!(init.code, 0, "{}", init.stderr);
        let save = run(&cwd, &["save", "--files", "--root", "./work"]);
        assert_eq!(save.code, 0, "{}", save.stderr);
        World { _temp: temp, cwd }
    }

    fn json(&self, args: &[&str]) -> JsonValue {
        let out = run(&self.cwd, args);
        assert_eq!(out.code, 0, "{}", out.stderr);
        checkpoint_format::parse_json(out.stdout.trim()).expect("JSON output")
    }

    fn head(&self, name: &str) -> Option<JsonValue> {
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

#[test]
fn fork_refusal_precedes_mutation_and_unknown_dry_run_is_not_a_preview() {
    let world = World::new("fork-refusal");
    let refused = run(&world.cwd, &["fork", "main", "side", "--dry-run"]);
    assert_eq!(refused.code, 1);
    assert!(refused
        .stderr
        .starts_with("REFUSED [ceremony/confirmation-required] Forking main:"));
    assert!(world.head("side").is_none(), "refusal created a head");

    let real = run(&world.cwd, &["fork", "main", "side", "--dry-run", "--yes"]);
    assert_eq!(real.code, 0, "{}", real.stderr);
    assert!(world.head("side").is_some(), "--yes is a real fork");
}

#[test]
fn fork_json_preserves_head_resolution_and_persisted_provenance() {
    let world = World::new("fork-json");
    let result = world.json(&["fork", "main", "side", "--yes", "--json"]);
    let object = result.as_object().expect("fork object");
    let from = object.get("from").and_then(JsonValue::as_object).unwrap();
    assert_eq!(from.get("kind"), Some(&JsonValue::from("head")));
    assert_eq!(from.get("head"), Some(&JsonValue::from("main")));
    assert_eq!(object.get("loaded"), Some(&JsonValue::Bool(false)));
    assert_eq!(object.get("named"), Some(&JsonValue::from("explicit")));
    assert_eq!(object.get("notices"), Some(&JsonValue::Array(Vec::new())));
    let side = object.get("head").and_then(JsonValue::as_object).unwrap();
    assert_eq!(side.get("forked_from"), Some(&JsonValue::from("main")));

    let journal = world.json(&["journal", "--all", "--json"]);
    let summary = journal
        .as_object()
        .and_then(|value| value.get("history"))
        .and_then(JsonValue::as_array)
        .and_then(|rows| {
            rows.iter().find(|row| {
                row.as_object()
                    .and_then(|value| value.get("command"))
                    .and_then(JsonValue::as_str)
                    == Some("fork")
            })
        })
        .and_then(JsonValue::as_object)
        .and_then(|row| row.get("summary"));
    assert_eq!(
        summary,
        Some(&JsonValue::from("fork of main into \"side\""))
    );
}

#[test]
fn fork_text_and_load_move_only_current() {
    let world = World::new("fork-load");
    let main = world.head("main").expect("main");
    let id = main
        .as_object()
        .and_then(|value| value.get("checkpoint_id"))
        .and_then(JsonValue::as_str)
        .unwrap();
    let output = run(&world.cwd, &["fork", "main", "playing", "--load", "--yes"]);
    assert_eq!(output.code, 0, "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!(
            "forked main -> head playing at {} (now playing it)\n",
            &id[..8]
        )
    );
    let playing = world.head("playing").expect("playing");
    assert_eq!(
        playing
            .as_object()
            .and_then(|value| value.get("checkpoint_id")),
        Some(&JsonValue::from(id))
    );
    assert_eq!(
        playing.as_object().and_then(|value| value.get("current")),
        Some(&JsonValue::Bool(true))
    );
}

#[test]
fn fork_implicit_current_default_name_and_checkpoint_target_are_exact() {
    let world = World::new("fork-default-cli");
    let main = world.head("main").expect("main");
    let id = main
        .as_object()
        .and_then(|value| value.get("checkpoint_id"))
        .and_then(JsonValue::as_str)
        .unwrap();
    let serial = &id[..8];
    let output = run(&world.cwd, &["fork", "--yes"]);
    assert_eq!(output.code, 0, "{}", output.stderr);
    let prefix = format!("forked current head -> head from-{serial}-");
    assert!(output.stdout.starts_with(&prefix), "{}", output.stdout);
    assert_eq!(
        output.stdout.lines().nth(1),
        Some("(name carries its provenance: forked-from serial + date)")
    );
    let default_name = output
        .stdout
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("forked current head -> head "))
        .and_then(|line| line.strip_suffix(&format!(" at {serial}")))
        .expect("default name in text");
    let date = default_name
        .strip_prefix(&format!("from-{serial}-"))
        .expect("provenance prefix");
    assert_eq!(date.len(), 10);
    assert!(date.bytes().enumerate().all(|(index, byte)| {
        if index == 4 || index == 7 {
            byte == b'-'
        } else {
            byte.is_ascii_digit()
        }
    }));
    let default = world.head(default_name).expect("default head");
    assert_eq!(
        default
            .as_object()
            .and_then(|value| value.get("forked_from")),
        Some(&JsonValue::from("main"))
    );

    let checkpoint = world.json(&["fork", serial, "by-id", "--yes", "--json"]);
    let from = checkpoint
        .as_object()
        .and_then(|value| value.get("from"))
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(from.get("kind"), Some(&JsonValue::from("checkpoint")));
    assert_eq!(from.get("head"), Some(&JsonValue::Null));
    assert_eq!(
        checkpoint
            .as_object()
            .and_then(|value| value.get("head"))
            .and_then(JsonValue::as_object)
            .and_then(|head| head.get("forked_from")),
        Some(&JsonValue::from(id))
    );
}

#[test]
fn fork_refusal_details_and_current_read_order_are_frozen() {
    let world = World::new("fork-order-cli");
    let refusal = run(&world.cwd, &["fork", "main", "side"]);
    assert_eq!(refusal.code, 1);
    for exact in [
        "\"verb\": \"fork\"",
        "\"consequence\": {",
        "\"head\": \"side\"",
        "\"destructive\": false",
        "\"capture_notices\": []",
        "\"confirm_with\": \"confirm: true (CLI: --yes)\"",
    ] {
        assert!(
            refusal.stderr.contains(exact),
            "missing {exact}:\n{}",
            refusal.stderr
        );
    }

    std::fs::write(world.cwd.join(".checkpoints/current-head.json"), b"{")
        .expect("malformed current");
    let malformed = run(&world.cwd, &["fork", "main", "side"]);
    assert_eq!(malformed.code, 1);
    assert!(!malformed.stderr.contains("ceremony/confirmation-required"));
    assert!(!world.cwd.join(".checkpoints/heads/side.json").exists());
}

#[test]
fn fork_slash_name_is_encoded_and_missing_targets_refuse() {
    let world = World::new("fork-platform-cli");
    let slash = run(&world.cwd, &["fork", "main", "topic/one", "--yes"]);
    assert_eq!(slash.code, 0, "{}", slash.stderr);
    assert!(world
        .cwd
        .join(".checkpoints/heads/topic%2Fone.json")
        .is_file());

    let missing_id = "f".repeat(64);
    let missing = run(&world.cwd, &["fork", &missing_id, "other", "--yes"]);
    assert_eq!(missing.code, 1);
    assert!(
        missing.stderr.starts_with("REFUSED [record/missing]"),
        "{}",
        missing.stderr
    );
    assert!(world.head("other").is_none());
}

#[test]
fn fork_compiled_cli_prefers_a_head_over_the_same_record_prefix() {
    let world = World::new("fork-conflict-cli");
    let main = world.head("main").expect("main");
    let id = main
        .as_object()
        .and_then(|value| value.get("checkpoint_id"))
        .and_then(JsonValue::as_str)
        .unwrap();
    let serial = &id[..8];

    let collision = run(&world.cwd, &["fork", "main", serial, "--yes"]);
    assert_eq!(collision.code, 0, "{}", collision.stderr);
    let result = world.json(&["fork", serial, "winner", "--yes", "--json"]);
    let from = result
        .as_object()
        .and_then(|value| value.get("from"))
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(from.get("kind"), Some(&JsonValue::from("head")));
    assert_eq!(from.get("head"), Some(&JsonValue::from(serial)));
    assert_eq!(
        result
            .as_object()
            .and_then(|value| value.get("head"))
            .and_then(JsonValue::as_object)
            .and_then(|head| head.get("forked_from")),
        Some(&JsonValue::from(serial))
    );
}

#[test]
fn fork_real_binary_matches_frozen_javascript_for_the_same_journey() {
    let source = TempDir::new("fork-differential-source");
    let source_cwd = source.0.join("box");
    let source_root = source_cwd.join("work");
    std::fs::create_dir_all(&source_root).unwrap();
    std::fs::write(source_root.join("one.txt"), b"one\n").unwrap();
    let init = run_js(&source_cwd, &["init", "--project", "head-verbs"]);
    assert_eq!(init.code, 0, "{}", init.stderr);
    let save = run_js(&source_cwd, &["save", "--files", "--root", "./work"]);
    assert_eq!(save.code, 0, "{}", save.stderr);
    let twins = TempDir::new("fork-differential-twins");
    let rust = twins.0.join("rust");
    let js = twins.0.join("js");
    copy_dir(&source_cwd, &rust);
    copy_dir(&source_cwd, &js);

    let rust_out = run(&rust, &["fork", "main", "side", "--yes"]);
    let js_out = run_js(&js, &["fork", "main", "side", "--yes"]);
    assert_eq!(
        rust_out.code, js_out.code,
        "rust stderr={} js stderr={}",
        rust_out.stderr, js_out.stderr
    );
    assert_eq!(rust_out.stdout, js_out.stdout);
    assert_eq!(rust_out.stderr, js_out.stderr);

    let rust_head = checkpoint_format::parse_json(
        &std::fs::read_to_string(rust.join(".checkpoints/heads/side.json")).unwrap(),
    )
    .unwrap();
    let js_head = checkpoint_format::parse_json(
        &std::fs::read_to_string(js.join(".checkpoints/heads/side.json")).unwrap(),
    )
    .unwrap();
    for key in ["name", "checkpoint_id", "promoted", "forked_from"] {
        assert_eq!(
            rust_head.as_object().and_then(|value| value.get(key)),
            js_head.as_object().and_then(|value| value.get(key)),
            "head field {key}"
        );
    }

    let rust_journal = std::fs::read_to_string(rust.join(".checkpoints/journal.jsonl")).unwrap();
    let js_journal = std::fs::read_to_string(js.join(".checkpoints/journal.jsonl")).unwrap();
    assert_eq!(
        fork_journal_fact(&rust_journal),
        fork_journal_fact(&js_journal)
    );
}

#[test]
fn delete_usage_guards_force_and_json_are_exact() {
    let world = World::new("delete-cli");
    let usage = run(&world.cwd, &["delete"]);
    assert_eq!(usage.code, 1);
    assert!(usage
        .stderr
        .starts_with("REFUSED [cli/usage] usage: checkpoint delete <head> [--force]"));
    let empty = run(&world.cwd, &["delete", ""]);
    assert_eq!(empty.code, 1);
    assert!(empty
        .stderr
        .starts_with("REFUSED [cli/usage] usage: checkpoint delete <head> [--force]"));

    let guarded = run(&world.cwd, &["delete", "main"]);
    assert_eq!(guarded.code, 1);
    assert!(guarded.stderr.starts_with("REFUSED [head/delete-current]"));
    assert!(world.head("main").is_some());

    let made = run(&world.cwd, &["fork", "main", "side", "--yes"]);
    assert_eq!(made.code, 0, "{}", made.stderr);
    let deleted = world.json(&["delete", "side", "--json"]);
    let object = deleted.as_object().unwrap();
    assert_eq!(
        object
            .get("deleted")
            .and_then(JsonValue::as_object)
            .and_then(|head| head.get("name")),
        Some(&JsonValue::from("side"))
    );
    assert!(matches!(
        object.get("freed_bytes_after_retention"),
        Some(JsonValue::Int(_))
    ));
    assert_eq!(
        object.get("safety_net"),
        Some(&JsonValue::from(
            "the checkpoints this head reached remain on disk and reachable by id until retention collects them"
        ))
    );
    assert_eq!(object.get("notices"), Some(&JsonValue::Array(Vec::new())));
    assert!(world.head("side").is_none());

    let forced = run(&world.cwd, &["delete", "main", "--force"]);
    assert_eq!(forced.code, 0, "{}", forced.stderr);
    assert!(world.head("main").is_none());
}

#[test]
fn delete_unknown_dry_run_is_real_and_missing_head_refuses() {
    let world = World::new("delete-dry-cli");
    assert_eq!(run(&world.cwd, &["fork", "main", "side", "--yes"]).code, 0);
    let deleted = run(&world.cwd, &["delete", "side", "--dry-run"]);
    assert_eq!(deleted.code, 0, "{}", deleted.stderr);
    assert!(world.head("side").is_none());
    let missing = run(&world.cwd, &["delete", "side"]);
    assert_eq!(missing.code, 1);
    assert!(missing.stderr.starts_with("REFUSED [head/missing]"));
}

#[test]
fn delete_promoted_last_and_embedded_name_edges_are_exact() {
    let world = World::new("delete-edges-cli");
    assert_eq!(run(&world.cwd, &["fork", "main", "side", "--yes"]).code, 0);
    let side_path = world.cwd.join(".checkpoints/heads/side.json");
    let mut side = checkpoint_format::parse_json(&std::fs::read_to_string(&side_path).unwrap())
        .unwrap()
        .as_object()
        .unwrap()
        .clone();
    side.set("promoted", JsonValue::Bool(true));
    std::fs::write(
        &side_path,
        checkpoint_format::canonical::stringify_json(&JsonValue::Object(side.clone())).unwrap(),
    )
    .unwrap();
    let promoted = run(&world.cwd, &["delete", "side"]);
    assert_eq!(promoted.code, 1);
    assert!(promoted
        .stderr
        .starts_with("REFUSED [head/delete-promoted]"));

    side.set("promoted", JsonValue::Bool(false));
    side.set("name", JsonValue::from("embedded"));
    std::fs::write(
        &side_path,
        checkpoint_format::canonical::stringify_json(&JsonValue::Object(side)).unwrap(),
    )
    .unwrap();
    let conflict = run(&world.cwd, &["delete", "side"]);
    assert_eq!(conflict.code, 0, "{}", conflict.stderr);
    assert!(conflict
        .stdout
        .starts_with("deleted head embedded (was at "));

    // Current still names main; removing it forcibly leaves `embedded` gone
    // and no heads. Recreate one noncurrent head, then the last guard speaks.
    assert_eq!(run(&world.cwd, &["fork", "main", "last", "--yes"]).code, 0);
    assert_eq!(run(&world.cwd, &["delete", "main", "--force"]).code, 0);
    let last = run(&world.cwd, &["delete", "last"]);
    assert_eq!(last.code, 1);
    assert!(last.stderr.starts_with("REFUSED [head/delete-last]"));
    assert!(last.stderr.contains("\"name\": \"last\""));
}

#[test]
fn delete_null_current_refuses_before_mutation_like_javascript() {
    let source = TempDir::new("delete-null-source");
    let cwd = source.0.join("box");
    let root = cwd.join("work");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("one.txt"), b"one\n").unwrap();
    assert_eq!(run_js(&cwd, &["init", "--project", "head-verbs"]).code, 0);
    assert_eq!(
        run_js(&cwd, &["save", "--files", "--root", "./work"]).code,
        0
    );
    assert_eq!(run_js(&cwd, &["fork", "main", "side", "--yes"]).code, 0);
    let twins = TempDir::new("delete-null-twins");
    let rust = twins.0.join("rust");
    let js = twins.0.join("js");
    copy_dir(&cwd, &rust);
    copy_dir(&cwd, &js);
    std::fs::write(rust.join(".checkpoints/current-head.json"), b"null\n").unwrap();
    std::fs::write(js.join(".checkpoints/current-head.json"), b"null\n").unwrap();
    let rust_out = run(&rust, &["delete", "side"]);
    let js_out = run_js(&js, &["delete", "side"]);
    assert_eq!(rust_out.code, 1, "{}", rust_out.stderr);
    assert_eq!(js_out.code, 1, "{}", js_out.stderr);
    assert!(
        rust_out.stderr.starts_with("REFUSED [EINVAL] store read"),
        "{}",
        rust_out.stderr
    );
    assert!(js_out.stderr.contains("TypeError"));
    assert!(rust.join(".checkpoints/heads/side.json").is_file());
    assert!(js.join(".checkpoints/heads/side.json").is_file());
}

#[test]
fn delete_scalar_current_matches_javascript_undefined_semantics() {
    let source = TempDir::new("delete-scalar-source");
    let cwd = source.0.join("box");
    let root = cwd.join("work");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("one.txt"), b"one\n").unwrap();
    assert_eq!(run_js(&cwd, &["init", "--project", "head-verbs"]).code, 0);
    assert_eq!(
        run_js(&cwd, &["save", "--files", "--root", "./work"]).code,
        0
    );
    assert_eq!(run_js(&cwd, &["fork", "main", "side", "--yes"]).code, 0);
    let twins = TempDir::new("delete-scalar-twins");
    let rust = twins.0.join("rust");
    let js = twins.0.join("js");
    copy_dir(&cwd, &rust);
    copy_dir(&cwd, &js);
    std::fs::write(rust.join(".checkpoints/current-head.json"), b"42\n").unwrap();
    std::fs::write(js.join(".checkpoints/current-head.json"), b"42\n").unwrap();
    let rust_out = run(&rust, &["delete", "side"]);
    let js_out = run_js(&js, &["delete", "side"]);
    assert_eq!(rust_out.code, js_out.code);
    assert_eq!(rust_out.stdout, js_out.stdout);
    assert!(!rust.join(".checkpoints/heads/side.json").exists());
    assert!(!js.join(".checkpoints/heads/side.json").exists());
}

#[test]
fn delete_unreadable_shapes_and_slash_filename_are_pinned() {
    let world = World::new("delete-hostile-cli");
    assert_eq!(
        run(&world.cwd, &["fork", "main", "topic/one", "--yes"]).code,
        0
    );
    let slash = run(&world.cwd, &["delete", "topic/one"]);
    assert_eq!(slash.code, 0, "{}", slash.stderr);
    assert!(!world
        .cwd
        .join(".checkpoints/heads/topic%2Fone.json")
        .exists());

    assert_eq!(run(&world.cwd, &["fork", "main", "side", "--yes"]).code, 0);
    std::fs::write(world.cwd.join(".checkpoints/heads/side.json"), [0xff]).unwrap();
    let bad_head = run(&world.cwd, &["delete", "side"]);
    assert_eq!(bad_head.code, 1);
    assert!(bad_head.stderr.starts_with("REFUSED [json/invalid-utf8]"));
    assert!(world.cwd.join(".checkpoints/heads/side.json").exists());

    std::fs::write(world.cwd.join(".checkpoints/current-head.json"), [0xff]).unwrap();
    let bad_current = run(&world.cwd, &["delete", "main", "--force"]);
    assert_eq!(bad_current.code, 1);
    assert!(bad_current
        .stderr
        .starts_with("REFUSED [json/invalid-utf8]"));
    assert!(world.cwd.join(".checkpoints/heads/main.json").exists());
}

#[test]
fn delete_crash_seam_is_reached_through_the_compiled_cli() {
    let world = World::new("delete-crash-cli");
    assert_eq!(run(&world.cwd, &["fork", "main", "side", "--yes"]).code, 0);
    let crashed = run_crash(
        &world.cwd,
        "delete:head-removed-journal-unwritten",
        &["delete", "side"],
    );
    assert_ne!(crashed.code, 0);
    assert!(crashed
        .stdout
        .contains("CRASH-POINT delete:head-removed-journal-unwritten"));
    assert!(!world.cwd.join(".checkpoints/heads/side.json").exists());
    let journal = std::fs::read_to_string(world.cwd.join(".checkpoints/journal.jsonl")).unwrap();
    assert!(!journal
        .lines()
        .any(|line| line.contains("\"command\":\"delete\"")));
}

#[test]
fn delete_real_binary_matches_frozen_javascript_journey() {
    let source = TempDir::new("delete-differential-source");
    let cwd = source.0.join("box");
    let root = cwd.join("work");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("one.txt"), b"one\n").unwrap();
    assert_eq!(run_js(&cwd, &["init", "--project", "head-verbs"]).code, 0);
    assert_eq!(
        run_js(&cwd, &["save", "--files", "--root", "./work"]).code,
        0
    );
    assert_eq!(run_js(&cwd, &["fork", "main", "side", "--yes"]).code, 0);
    let twins = TempDir::new("delete-differential-twins");
    let rust = twins.0.join("rust");
    let js = twins.0.join("js");
    copy_dir(&cwd, &rust);
    copy_dir(&cwd, &js);
    let rust_out = run(&rust, &["delete", "side"]);
    let js_out = run_js(&js, &["delete", "side"]);
    assert_eq!(rust_out.code, js_out.code, "{}", js_out.stderr);
    assert_eq!(rust_out.stdout, js_out.stdout);
    assert_eq!(rust_out.stderr, js_out.stderr);
    assert!(!rust.join(".checkpoints/heads/side.json").exists());
    assert!(!js.join(".checkpoints/heads/side.json").exists());

    let fact = |root: &Path| {
        let text = std::fs::read_to_string(root.join(".checkpoints/journal.jsonl")).unwrap();
        text.lines()
            .filter_map(|line| checkpoint_format::parse_json(line).ok())
            .find(|row| {
                row.as_object()
                    .and_then(|value| value.get("command"))
                    .and_then(JsonValue::as_str)
                    == Some("delete")
            })
            .and_then(|row| {
                row.as_object().map(|row| {
                    JsonValue::Object(checkpoint_format::JsonObject::from([
                        ("summary", row.get("summary").cloned().unwrap()),
                        ("inverse", row.get("inverse").cloned().unwrap()),
                        ("forward", row.get("forward").cloned().unwrap()),
                    ]))
                })
            })
            .unwrap()
    };
    assert_eq!(fact(&rust), fact(&js));
}

fn prepare_overwrite_world(tag: &str) -> (World, String, String) {
    let world = World::new(tag);
    let first = world
        .head("main")
        .and_then(|head| {
            head.as_object()
                .and_then(|value| value.get("checkpoint_id"))
                .and_then(JsonValue::as_str)
                .map(str::to_string)
        })
        .unwrap();
    std::fs::write(world.cwd.join("work/one.txt"), b"two\n").unwrap();
    let saved = run(&world.cwd, &["save", "--files", "--root", "./work"]);
    assert_eq!(saved.code, 0, "{}", saved.stderr);
    let second = world
        .head("main")
        .and_then(|head| {
            head.as_object()
                .and_then(|value| value.get("checkpoint_id"))
                .and_then(JsonValue::as_str)
                .map(str::to_string)
        })
        .unwrap();
    assert_ne!(first, second);
    assert_eq!(
        run(&world.cwd, &["fork", &first[..8], "side", "--yes"]).code,
        0
    );
    (world, first, second)
}

#[test]
fn overwrite_ceremony_json_rescue_and_journal_are_exact() {
    let (world, first, second) = prepare_overwrite_world("overwrite-cli");
    let refused = run(&world.cwd, &["overwrite", "main", "side"]);
    assert_eq!(refused.code, 1);
    assert!(refused
        .stderr
        .starts_with("REFUSED [ceremony/confirmation-required] Overwriting main:"));
    assert!(refused
        .stderr
        .contains("stay reachable via fork \"pre-side-"));
    assert!(refused.stderr.contains("\"capture_notices\": []"));
    assert!(refused
        .stderr
        .contains("\"confirm_with\": \"confirm: true (CLI: --yes)\""));
    assert_eq!(
        world
            .head("main")
            .and_then(|head| head.as_object()?.get("checkpoint_id").cloned()),
        Some(JsonValue::from(second.as_str()))
    );

    let result = world.json(&["overwrite", "main", "side", "--yes", "--json"]);
    let object = result.as_object().unwrap();
    let from = object.get("from").and_then(JsonValue::as_object).unwrap();
    assert_eq!(from.get("kind"), Some(&JsonValue::from("head")));
    assert_eq!(from.get("head"), Some(&JsonValue::from("side")));
    assert_eq!(from.get("id"), Some(&JsonValue::from(first.as_str())));
    assert_eq!(
        object.get("previous_checkpoint_id"),
        Some(&JsonValue::from(second.as_str()))
    );
    let rescue = object
        .get("rescue_head")
        .and_then(JsonValue::as_object)
        .unwrap();
    let rescue_name = rescue.get("name").and_then(JsonValue::as_str).unwrap();
    assert!(rescue_name.starts_with("pre-side-"));
    assert_eq!(
        rescue.get("checkpoint_id"),
        Some(&JsonValue::from(second.as_str()))
    );
    assert_eq!(rescue.get("forked_from"), Some(&JsonValue::from("main")));
    assert_eq!(object.get("notices"), Some(&JsonValue::Array(Vec::new())));
    assert_eq!(
        world
            .head("main")
            .and_then(|head| head.as_object()?.get("checkpoint_id").cloned()),
        Some(JsonValue::from(first.as_str()))
    );

    let journal = std::fs::read_to_string(world.cwd.join(".checkpoints/journal.jsonl")).unwrap();
    let row = journal
        .lines()
        .filter_map(|line| checkpoint_format::parse_json(line).ok())
        .find(|row| {
            row.as_object()
                .and_then(|value| value.get("command"))
                .and_then(JsonValue::as_str)
                == Some("overwrite")
        })
        .unwrap();
    for state in ["inverse", "forward"] {
        let heads = row
            .as_object()
            .and_then(|value| value.get(state))
            .and_then(JsonValue::as_object)
            .and_then(|value| value.get("heads"))
            .and_then(JsonValue::as_object)
            .unwrap();
        assert!(heads.get("main").is_some());
        assert!(heads.get(rescue_name).is_some());
    }
}

#[test]
fn overwrite_usage_missing_and_unknown_dry_run_are_exact() {
    let world = World::new("overwrite-usage-cli");
    for args in [vec!["overwrite"], vec!["overwrite", "main"]] {
        let out = run(&world.cwd, &args);
        assert_eq!(out.code, 1);
        assert!(out.stderr.starts_with(
            "REFUSED [cli/usage] usage: checkpoint overwrite <head> <checkpoint-or-head>"
        ));
    }
    let empty = run(&world.cwd, &["overwrite", "main", ""]);
    assert_eq!(empty.code, 1);
    assert!(empty.stderr.starts_with(
        "REFUSED [cli/usage] usage: checkpoint overwrite <head> <checkpoint-or-head>"
    ));
    let missing = run(&world.cwd, &["overwrite", "absent", "main", "--yes"]);
    assert_eq!(missing.code, 1);
    assert!(missing.stderr.starts_with("REFUSED [head/missing]"));

    assert_eq!(run(&world.cwd, &["fork", "main", "side", "--yes"]).code, 0);
    let real = run(
        &world.cwd,
        &["overwrite", "main", "side", "--dry-run", "--yes"],
    );
    assert_eq!(real.code, 0, "{}", real.stderr);
}

#[test]
fn missing_store_precedes_delete_and_overwrite_usage_like_javascript() {
    let temp = TempDir::new("head-verb-open-order");
    for command in ["delete", "overwrite"] {
        let rust = run(&temp.0, &[command]);
        let js = run_js(&temp.0, &[command]);
        assert_eq!(rust.code, 1);
        assert_eq!(js.code, 1);
        assert!(rust.stderr.starts_with("REFUSED [cli/no-project]"));
        assert!(js.stderr.starts_with("REFUSED [cli/no-project]"));
    }
}

#[test]
fn head_verbs_load_the_shared_key_before_any_mutation() {
    for (tag, args) in [
        (
            "fork-key-order",
            vec![
                "fork",
                "main",
                "side",
                "--yes",
                "--key-file",
                "/definitely/absent",
            ],
        ),
        (
            "delete-key-order",
            vec![
                "delete",
                "main",
                "--force",
                "--key-file",
                "/definitely/absent",
            ],
        ),
        (
            "overwrite-key-order",
            vec![
                "overwrite",
                "main",
                "main",
                "--yes",
                "--key-file",
                "/definitely/absent",
            ],
        ),
    ] {
        let world = World::new(tag);
        let heads_before = std::fs::read_dir(world.cwd.join(".checkpoints/heads"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        let journal_before = std::fs::read(world.cwd.join(".checkpoints/journal.jsonl")).unwrap();
        let outcome = run(&world.cwd, &args);
        assert_eq!(outcome.code, 1);
        assert!(
            outcome.stderr.contains("ENOENT")
                || outcome.stderr.contains("not found")
                || outcome.stderr.contains("No such file"),
            "{}",
            outcome.stderr
        );
        let heads_after = std::fs::read_dir(world.cwd.join(".checkpoints/heads"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(heads_after, heads_before);
        assert_eq!(
            std::fs::read(world.cwd.join(".checkpoints/journal.jsonl")).unwrap(),
            journal_before
        );
    }
}

#[test]
fn overwrite_both_crash_seams_are_reached_through_the_compiled_cli() {
    for (index, seam) in [
        "overwrite:rescue-created-head-unmoved",
        "overwrite:head-moved-journal-unwritten",
    ]
    .into_iter()
    .enumerate()
    {
        let (world, _first, _second) = prepare_overwrite_world(&format!("overwrite-crash-{index}"));
        let crashed = run_crash(&world.cwd, seam, &["overwrite", "main", "side", "--yes"]);
        assert_ne!(crashed.code, 0);
        assert!(crashed.stdout.contains(&format!("CRASH-POINT {seam}")));
        let journal =
            std::fs::read_to_string(world.cwd.join(".checkpoints/journal.jsonl")).unwrap();
        assert!(!journal
            .lines()
            .any(|line| line.contains("\"command\":\"overwrite\"")));
    }
}

#[test]
fn overwrite_real_binary_matches_frozen_javascript_journey() {
    let source = TempDir::new("overwrite-differential-source");
    let cwd = source.0.join("box");
    let root = cwd.join("work");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("one.txt"), b"one\n").unwrap();
    assert_eq!(run_js(&cwd, &["init", "--project", "head-verbs"]).code, 0);
    assert_eq!(
        run_js(&cwd, &["save", "--files", "--root", "./work"]).code,
        0
    );
    let heads = run_js(&cwd, &["heads", "--json"]);
    let first = checkpoint_format::parse_json(heads.stdout.trim())
        .unwrap()
        .as_object()
        .and_then(|value| value.get("heads"))
        .and_then(JsonValue::as_array)
        .and_then(|heads| heads.first())
        .and_then(JsonValue::as_object)
        .and_then(|head| head.get("checkpoint_id"))
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    std::fs::write(root.join("one.txt"), b"two\n").unwrap();
    assert_eq!(
        run_js(&cwd, &["save", "--files", "--root", "./work"]).code,
        0
    );
    assert_eq!(
        run_js(&cwd, &["fork", &first[..8], "side", "--yes"]).code,
        0
    );

    let twins = TempDir::new("overwrite-differential-twins");
    let rust = twins.0.join("rust");
    let js = twins.0.join("js");
    copy_dir(&cwd, &rust);
    copy_dir(&cwd, &js);
    let rust_out = run(&rust, &["overwrite", "main", "side", "--yes"]);
    let js_out = run_js(&js, &["overwrite", "main", "side", "--yes"]);
    assert_eq!(rust_out.code, js_out.code, "{}", js_out.stderr);
    assert_eq!(rust_out.stdout, js_out.stdout);
    assert_eq!(rust_out.stderr, js_out.stderr);

    let head_fact = |root: &Path, name: &str| {
        let encoded = name.replace('/', "%2F");
        let value = checkpoint_format::parse_json(
            &std::fs::read_to_string(
                root.join(".checkpoints/heads")
                    .join(format!("{encoded}.json")),
            )
            .unwrap(),
        )
        .unwrap();
        durable_head_fact(Some(&value))
    };
    assert_eq!(head_fact(&rust, "main"), head_fact(&js, "main"));
    let rescue = std::fs::read_dir(rust.join(".checkpoints/heads"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .find(|name| name.starts_with("pre-side-") && name.ends_with(".json"))
        .unwrap()
        .trim_end_matches(".json")
        .to_string();
    assert_eq!(head_fact(&rust, &rescue), head_fact(&js, &rescue));

    let row_fact = |root: &Path| {
        let journal = std::fs::read_to_string(root.join(".checkpoints/journal.jsonl")).unwrap();
        let row = journal
            .lines()
            .filter_map(|line| checkpoint_format::parse_json(line).ok())
            .find(|row| {
                row.as_object()
                    .and_then(|value| value.get("command"))
                    .and_then(JsonValue::as_str)
                    == Some("overwrite")
            })
            .unwrap();
        let row = row.as_object().unwrap();
        JsonValue::Object(checkpoint_format::JsonObject::from([
            ("summary", row.get("summary").cloned().unwrap()),
            (
                "inverse_current",
                row.get("inverse")
                    .and_then(JsonValue::as_object)
                    .and_then(|state| state.get("current"))
                    .cloned()
                    .unwrap(),
            ),
            (
                "forward_current",
                row.get("forward")
                    .and_then(JsonValue::as_object)
                    .and_then(|state| state.get("current"))
                    .cloned()
                    .unwrap(),
            ),
        ]))
    };
    assert_eq!(row_fact(&rust), row_fact(&js));
}
