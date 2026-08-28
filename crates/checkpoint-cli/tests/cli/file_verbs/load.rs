use checkpoint_format::{canonical_bytes, JsonObject, JsonValue};

use super::support::*;

fn field<'a>(value: &'a JsonValue, key: &str) -> &'a JsonValue {
    value.as_object().unwrap().get(key).unwrap()
}

#[test]
fn load_real_binary_restores_files_moves_pointer_and_reports_json_and_text() {
    let temp = TempDir::new("load-happy");
    initialize(&temp.0, false);
    std::fs::write(temp.0.join("work/one.txt"), b"changed\n").unwrap();
    std::fs::write(temp.0.join("work/extra.txt"), b"extra\n").unwrap();
    let out = run(
        &temp.0,
        &[
            "load",
            "main",
            "--root",
            "./work",
            "--yes",
            "--confirm-unusual",
            "--json",
        ],
    );
    assert_eq!(out.code, 0, "{}", out.stderr);
    let payload = json(&out);
    assert_eq!(field(&payload, "current"), &JsonValue::from("main"));
    let files = field(&payload, "files").as_object().unwrap();
    assert_eq!(files.get("state"), Some(&JsonValue::from("restored")));
    let summary = files.get("summary").unwrap().as_object().unwrap();
    assert_eq!(summary.get("deleted"), Some(&JsonValue::Int(1)));
    assert_eq!(summary.get("written"), Some(&JsonValue::Int(1)));
    assert_eq!(
        std::fs::read(temp.0.join("work/one.txt")).unwrap(),
        b"saved\n"
    );
    assert!(!temp.0.join("work/extra.txt").exists());
    assert!(files
        .get("rescue_head")
        .and_then(JsonValue::as_str)
        .unwrap()
        .starts_with("pre-load-"));

    let text = run(&temp.0, &["load", "main", "--root", "./work", "--yes"]);
    assert_eq!(text.code, 0, "{}", text.stderr);
    assert!(text.stdout.starts_with("now playing main\n"));
    assert!(text.stdout.contains("BEFORE deleting anything"));
}

#[test]
fn load_dry_run_and_unconfirmed_ceremony_change_no_bytes() {
    let temp = TempDir::new("load-dry");
    initialize(&temp.0, false);
    std::fs::write(temp.0.join("work/one.txt"), b"changed\n").unwrap();
    let before_tree = tree_bytes(&temp.0.join("work"));
    let before_store = tree_bytes(&temp.0.join(".checkpoints"));
    let dry = run(&temp.0, &["load", "main", "--root", "./work", "--dry-run"]);
    assert_eq!(dry.code, 0, "{}", dry.stderr);
    assert!(dry
        .stdout
        .ends_with("nothing was changed — this was a dry run\n"));
    assert_eq!(tree_bytes(&temp.0.join("work")), before_tree);
    assert_eq!(tree_bytes(&temp.0.join(".checkpoints")), before_store);

    let refused = run(&temp.0, &["load", "main", "--root", "./work"]);
    assert_eq!(refused.code, 1);
    assert!(refused
        .stderr
        .starts_with("REFUSED [ceremony/confirmation-required]"));
    assert_eq!(tree_bytes(&temp.0.join("work")), before_tree);
    assert_eq!(tree_bytes(&temp.0.join(".checkpoints")), before_store);
}

#[test]
fn load_missing_operand_opens_store_before_usage_and_bad_key_precedes_motion() {
    let temp = TempDir::new("load-open-order");
    let absent = run(&temp.0, &["load"]);
    assert_eq!(absent.code, 1);
    assert!(absent.stderr.contains("cli/no-project"));
    initialize(&temp.0, false);
    let before = tree_bytes(&temp.0.join(".checkpoints"));
    let bad_key = run(
        &temp.0,
        &["load", "main", "--yes", "--key-file", "/definitely/absent"],
    );
    assert_eq!(bad_key.code, 1);
    assert_eq!(tree_bytes(&temp.0.join(".checkpoints")), before);
}

#[test]
fn load_malformed_head_is_exact_record_bad_id_and_zero_write() {
    let temp = TempDir::new("load-bad-head");
    initialize(&temp.0, false);
    let head_path = temp.0.join(".checkpoints/heads/main.json");
    let mut head = checkpoint_format::parse_json(&std::fs::read_to_string(&head_path).unwrap())
        .unwrap()
        .into_object()
        .unwrap();
    head.set(
        "checkpoint_id",
        JsonValue::Array(vec![JsonValue::Int(1), JsonValue::Null]),
    );
    std::fs::write(
        &head_path,
        canonical_bytes(&JsonValue::Object(head)).unwrap(),
    )
    .unwrap();
    let before = tree_bytes(&temp.0.join(".checkpoints"));
    let out = run(&temp.0, &["load", "main", "--yes", "--json"]);
    assert_eq!(out.code, 1);
    assert_eq!(
        out.stderr,
        "REFUSED [record/bad-id] not a checkpoint id: 1,\n{\n  \"id\": [\n    1,\n    null\n  ]\n}\n"
    );
    assert_eq!(tree_bytes(&temp.0.join(".checkpoints")), before);
}

#[test]
fn load_pointer_only_absent_lane_moves_current_and_names_reason() {
    let temp = TempDir::new("load-absent");
    std::fs::create_dir_all(&temp.0).unwrap();
    let init = run(&temp.0, &["init", "--project", "wave3"]);
    assert_eq!(init.code, 0, "{}", init.stderr);
    let publisher = checkpoint_store::Publisher::open(&temp.0.join(".checkpoints")).unwrap();
    checkpoint_store::checkpoint(
        &publisher,
        "wave3",
        "root",
        || 1_767_225_600_000,
        &checkpoint_store::CheckpointArgs::new(vec![], "2026-08-25T12:00:00.000Z"),
    )
    .unwrap();
    let out = run(&temp.0, &["load", "main", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let payload = json(&out);
    assert_eq!(
        field(&payload, "files").as_object().unwrap().get("state"),
        Some(&JsonValue::from("absent"))
    );
    assert_eq!(
        field(&payload, "notices")
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .as_object()
            .unwrap()
            .get("code"),
        Some(&JsonValue::from("load/files-absent"))
    );
}

fn normalized(value: &JsonValue) -> JsonValue {
    let files = field(value, "files").as_object().unwrap();
    let summary = files.get("summary").and_then(JsonValue::as_object);
    JsonValue::Object(JsonObject::from([
        ("current", field(value, "current").clone()),
        ("previous", field(value, "previous").clone()),
        ("files_state", files.get("state").cloned().unwrap()),
        (
            "deleted",
            summary
                .and_then(|summary| summary.get("deleted"))
                .cloned()
                .unwrap_or(JsonValue::Null),
        ),
        (
            "written",
            summary
                .and_then(|summary| summary.get("written"))
                .cloned()
                .unwrap_or(JsonValue::Null),
        ),
    ]))
}

#[test]
fn load_compiled_rust_and_frozen_node_match_normalized_journey_and_tree() {
    let rust = TempDir::new("load-rust-twin");
    let node = TempDir::new("load-node-twin");
    initialize(&rust.0, false);
    initialize(&node.0, true);
    for cwd in [&rust.0, &node.0] {
        std::fs::write(cwd.join("work/one.txt"), b"changed\n").unwrap();
        std::fs::write(cwd.join("work/extra.txt"), b"extra\n").unwrap();
    }
    let args = [
        "load",
        "main",
        "--root",
        "./work",
        "--yes",
        "--confirm-unusual",
        "--json",
    ];
    let rust_out = run(&rust.0, &args);
    let node_out = run_js(&node.0, &args);
    assert_eq!(rust_out.code, 0, "{}", rust_out.stderr);
    assert_eq!(node_out.code, 0, "{}", node_out.stderr);
    assert_eq!(normalized(&json(&rust_out)), normalized(&json(&node_out)));
    assert_eq!(
        tree_bytes(&rust.0.join("work")),
        tree_bytes(&node.0.join("work"))
    );
}

#[test]
fn load_stale_at_refuses_before_tree_effects() {
    let temp = TempDir::new("load-stale-at");
    initialize(&temp.0, false);
    let old = checkpoint_format::parse_json(
        &std::fs::read_to_string(temp.0.join(".checkpoints/heads/main.json")).unwrap(),
    )
    .unwrap();
    let old_id = old
        .as_object()
        .unwrap()
        .get("checkpoint_id")
        .and_then(JsonValue::as_str)
        .unwrap();
    let old_serial = &old_id[..8];
    std::fs::write(temp.0.join("work/one.txt"), b"new save\n").unwrap();
    let save = run(&temp.0, &["save", "--files", "--root", "./work"]);
    assert_eq!(save.code, 0, "{}", save.stderr);
    std::fs::write(temp.0.join("work/one.txt"), b"live bytes\n").unwrap();
    let before = tree_bytes(&temp.0.join("work"));
    let out = run(
        &temp.0,
        &[
            "load", "main", "--at", old_serial, "--root", "./work", "--yes",
        ],
    );
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("REFUSED [head/tip-moved]"));
    assert_eq!(tree_bytes(&temp.0.join("work")), before);
}

#[test]
fn load_cross_root_requires_consent_then_restores() {
    let temp = TempDir::new("load-cross-root");
    initialize(&temp.0, false);
    let other = temp.0.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let refused = run(&temp.0, &["load", "main", "--root", "./other", "--yes"]);
    assert_eq!(refused.code, 1);
    assert!(refused.stderr.contains("REFUSED [files/root-mismatch]"));
    let accepted = run(
        &temp.0,
        &[
            "load",
            "main",
            "--root",
            "./other",
            "--accept-different-root",
            "--yes",
        ],
    );
    assert_eq!(accepted.code, 0, "{}", accepted.stderr);
    assert_eq!(std::fs::read(other.join("one.txt")).unwrap(), b"saved\n");
}

#[test]
fn load_files_then_pointer_crash_window_is_reopenable_and_rerunnable() {
    let temp = TempDir::new("load-crash-window");
    initialize(&temp.0, false);
    std::fs::write(temp.0.join("work/one.txt"), b"changed\n").unwrap();
    let killed = run_crash(
        &temp.0,
        "load:files-restored-current-unmoved",
        &["load", "main", "--root", "./work", "--yes"],
    );
    assert_ne!(killed.code, 0);
    assert_eq!(
        std::fs::read(temp.0.join("work/one.txt")).unwrap(),
        b"saved\n"
    );
    let rerun = run(&temp.0, &["load", "main", "--root", "./work", "--yes"]);
    assert_eq!(rerun.code, 0, "{}", rerun.stderr);
    assert!(rerun.stdout.starts_with("now playing main\n"));
}

#[test]
fn load_rescue_head_is_independently_loadable_through_the_binary() {
    let temp = TempDir::new("load-rescue-loadable");
    initialize(&temp.0, false);
    std::fs::write(temp.0.join("work/one.txt"), b"displaced\n").unwrap();
    let first = run(
        &temp.0,
        &["load", "main", "--root", "./work", "--yes", "--json"],
    );
    assert_eq!(first.code, 0, "{}", first.stderr);
    let rescue = field(&json(&first), "files")
        .as_object()
        .unwrap()
        .get("rescue_head")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    let recovered = temp.0.join("recovered");
    std::fs::create_dir_all(&recovered).unwrap();
    let second = run(
        &temp.0,
        &[
            "load",
            &rescue,
            "--root",
            "./recovered",
            "--accept-different-root",
            "--yes",
        ],
    );
    assert_eq!(second.code, 0, "{}", second.stderr);
    assert_eq!(
        std::fs::read(recovered.join("one.txt")).unwrap(),
        b"displaced\n"
    );
}
