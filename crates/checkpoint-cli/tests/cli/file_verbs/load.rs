use checkpoint_format::{canonical_bytes, JsonValue};

use super::support::{
    initialize, json, normalized, normalized_json_tree, run, run_crash, run_js, tree_bytes, TempDir,
};

fn current(cwd: &std::path::Path) -> String {
    checkpoint_format::parse_json(
        &std::fs::read_to_string(cwd.join(".checkpoints/current-head.json")).unwrap(),
    )
    .unwrap()
    .as_object()
    .and_then(|value| value.get("name"))
    .and_then(JsonValue::as_str)
    .unwrap()
    .to_string()
}

fn move_to_side(cwd: &std::path::Path, js: bool) {
    let outcome = if js {
        run_js(cwd, &["fork", "main", "side", "--load", "--yes"])
    } else {
        run(cwd, &["fork", "main", "side", "--load", "--yes"])
    };
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(current(cwd), "side");
}

fn field<'a>(value: &'a JsonValue, key: &str) -> &'a JsonValue {
    value.as_object().unwrap().get(key).unwrap()
}

#[test]
fn load_real_binary_restores_files_moves_pointer_and_reports_json_and_text() {
    let temp = TempDir::new("load-happy");
    initialize(&temp.0, false);
    move_to_side(&temp.0, false);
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
    assert_eq!(field(&payload, "previous"), &JsonValue::from("side"));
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
    let lines: Vec<_> = text.stdout.lines().collect();
    assert_eq!(lines.len(), 3, "{}", text.stdout);
    assert_eq!(lines[0], "current head is main");
    assert!(
        lines[1].starts_with("rescued the pre-load tree as checkpoint pre-load-")
            && lines[1].ends_with(" BEFORE deleting anything"),
        "{}",
        lines[1]
    );
    assert_eq!(
        lines[2],
        "deleted 0 file(s), wrote 0 (0 of them OVERWRITING 0 bytes of changed content), verified 1 already correct"
    );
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
fn load_argv_defaults_missing_head_and_at_value_match_the_frozen_boundary() {
    let temp = TempDir::new("load-argv");
    initialize(&temp.0, false);

    let missing = run(&temp.0, &["load", "does-not-exist", "--yes"]);
    assert_eq!(missing.code, 1);
    assert!(missing.stderr.starts_with("REFUSED [head/missing]"));

    let missing_at = run(&temp.0, &["load", "main", "--at", "--yes"]);
    assert_eq!(missing_at.code, 2);
    assert_eq!(
        missing_at.stderr,
        "REFUSED [cli/flag-missing-value] --at needs a value — got the flag \"--yes\"\nhint: write --at <value> or --at=<value> (see `ckpt --help`)\n"
    );
    // The structured detail the old blob carried now rides in the envelope.
    let missing_at = run(&temp.0, &["load", "main", "--at", "--yes", "--json"]);
    assert_eq!(missing_at.code, 2);
    let envelope = checkpoint_format::parse_json(&missing_at.stdout).unwrap();
    assert_eq!(
        envelope.as_object().unwrap().get("details"),
        checkpoint_format::parse_json(
            "{\"flag\": \"at\", \"got\": \"--yes\", \"hint\": \"write --at <value> or --at=<value>\"}"
        )
        .ok()
        .as_ref()
    );

    let cwd_default = TempDir::new("load-cwd-default");
    std::fs::write(cwd_default.0.join("one.txt"), b"saved\n").unwrap();
    assert_eq!(run(&cwd_default.0, &["init", "--project", "wave3"]).code, 0);
    assert_eq!(
        run(&cwd_default.0, &["save", "--files", "--root", "."]).code,
        0
    );
    std::fs::write(cwd_default.0.join("one.txt"), b"changed\n").unwrap();
    let default_root = run(&cwd_default.0, &["load", "main", "ignored", "--yes"]);
    assert_eq!(default_root.code, 0, "{}", default_root.stderr);
    assert_eq!(
        std::fs::read(cwd_default.0.join("one.txt")).unwrap(),
        b"saved\n"
    );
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
        "REFUSED [record/bad-id] not a checkpoint id: 1,\n"
    );
    // Under --json the detail is in the single envelope on stdout.
    let envelope = checkpoint_format::parse_json(&out.stdout).unwrap();
    assert_eq!(
        envelope.as_object().unwrap().get("details"),
        checkpoint_format::parse_json("{\"id\": [1, null]}")
            .ok()
            .as_ref()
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

#[test]
fn load_pruned_files_lane_moves_only_the_pointer_and_names_cannot_tell() {
    fn find_record(root: &std::path::Path, id: &str) -> Option<std::path::PathBuf> {
        for entry in std::fs::read_dir(root).ok()? {
            let entry = entry.ok()?;
            if entry.file_type().ok()?.is_dir() {
                if let Some(found) = find_record(&entry.path(), id) {
                    return Some(found);
                }
            } else if entry.file_name().to_string_lossy().contains(id) {
                return Some(entry.path());
            }
        }
        None
    }

    let temp = TempDir::new("load-pruned");
    initialize(&temp.0, false);
    move_to_side(&temp.0, false);
    let main = checkpoint_format::parse_json(
        &std::fs::read_to_string(temp.0.join(".checkpoints/heads/main.json")).unwrap(),
    )
    .unwrap();
    let id = main
        .as_object()
        .and_then(|head| head.get("checkpoint_id"))
        .and_then(JsonValue::as_str)
        .unwrap();
    std::fs::remove_file(find_record(&temp.0.join(".checkpoints/records"), id).unwrap()).unwrap();
    let before_work = tree_bytes(&temp.0.join("work"));
    let out = run(&temp.0, &["load", "main", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let payload = json(&out);
    assert_eq!(current(&temp.0), "main");
    assert_eq!(tree_bytes(&temp.0.join("work")), before_work);
    assert_eq!(
        field(&payload, "files").as_object().unwrap().get("state"),
        Some(&JsonValue::from("cannot-tell"))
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
        Some(&JsonValue::from("load/files-cannot-tell"))
    );
}

#[test]
fn load_unfinished_restore_and_unusual_deletes_refuse_before_effects() {
    let unfinished = TempDir::new("load-unfinished");
    initialize(&unfinished.0, false);
    std::fs::write(unfinished.0.join("work/one.txt"), b"changed\n").unwrap();
    let interrupted = run_crash(
        &unfinished.0,
        "restore:rescued-nothing-deleted",
        &["load", "main", "--root", "./work", "--yes"],
    );
    assert_ne!(interrupted.code, 0);
    assert!(unfinished
        .0
        .join(".checkpoints/restore/restore-intent.json")
        .exists());
    let before = tree_bytes(&unfinished.0.join("work"));
    let blocked = run(
        &unfinished.0,
        &["load", "main", "--root", "./work", "--yes"],
    );
    assert_eq!(blocked.code, 1);
    assert!(
        blocked
            .stderr
            .contains("restore/incomplete-restore-present"),
        "{}",
        blocked.stderr
    );
    assert_eq!(tree_bytes(&unfinished.0.join("work")), before);

    let unusual = TempDir::new("load-unusual");
    initialize(&unusual.0, false);
    std::fs::write(unusual.0.join("work/never-one"), b"one").unwrap();
    std::fs::write(unusual.0.join("work/never-two"), b"two").unwrap();
    let before = tree_bytes(&unusual.0.join("work"));
    let refused = run(&unusual.0, &["load", "main", "--root", "./work", "--yes"]);
    assert_eq!(refused.code, 1);
    assert!(refused.stderr.contains("restore/unusual-delete-set"));
    assert_eq!(tree_bytes(&unusual.0.join("work")), before);
    let accepted = run(
        &unusual.0,
        &[
            "load",
            "main",
            "--root",
            "./work",
            "--yes",
            "--confirm-unusual",
        ],
    );
    assert_eq!(accepted.code, 0, "{}", accepted.stderr);
    assert!(!unusual.0.join("work/never-one").exists());
    assert!(!unusual.0.join("work/never-two").exists());
}

fn last_load_journal_fact(cwd: &std::path::Path) -> JsonValue {
    std::fs::read_to_string(cwd.join(".checkpoints/journal.jsonl"))
        .unwrap()
        .lines()
        .filter_map(|line| checkpoint_format::parse_json(line).ok())
        .filter(|row| {
            row.as_object()
                .and_then(|value| value.get("command"))
                .and_then(JsonValue::as_str)
                == Some("load")
        })
        .map(|row| normalized(&row))
        .next_back()
        .expect("load journal row")
}

fn restore_intent_fact(cwd: &std::path::Path) -> JsonValue {
    let value = checkpoint_format::parse_json(
        &std::fs::read_to_string(cwd.join(".checkpoints/restore/restore-intent.json")).unwrap(),
    )
    .unwrap();
    let object = value.as_object().unwrap();
    JsonValue::Object(checkpoint_format::JsonObject::from(
        [
            "record_type",
            "root",
            "root_id",
            "rescue_ref",
            "rescue_head",
            "phase",
            "announced",
            "confirmed_unusual",
            "unusual_reasons",
            "planned_deletes",
            "planned_writes",
        ]
        .map(|key| (key, object.get(key).cloned().unwrap_or(JsonValue::Null))),
    ))
}

#[test]
#[ignore = "intentionally diverges from the retired JS engine: rescue heads carry rescue: true"]
fn load_compiled_rust_and_frozen_node_match_normalized_journey_and_tree() {
    let rust = TempDir::new("load-rust-twin");
    let node = TempDir::new("load-node-twin");
    initialize(&rust.0, false);
    initialize(&node.0, true);
    move_to_side(&rust.0, false);
    move_to_side(&node.0, true);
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
    let rust_json = json(&rust_out);
    let node_json = json(&node_out);
    for key in ["payload", "plan", "floor_paths", "captured_paths"] {
        assert!(field(&rust_json, "files")
            .as_object()
            .unwrap()
            .contains_key(key));
    }
    assert_eq!(normalized(&rust_json), normalized(&node_json));
    assert_eq!(
        tree_bytes(&rust.0.join("work")),
        tree_bytes(&node.0.join("work"))
    );
    assert_eq!(
        normalized_json_tree(&rust.0.join(".checkpoints/heads"), true),
        normalized_json_tree(&node.0.join(".checkpoints/heads"), true)
    );
    assert_eq!(
        normalized(
            &checkpoint_format::parse_json(
                &std::fs::read_to_string(rust.0.join(".checkpoints/current-head.json")).unwrap(),
            )
            .unwrap()
        ),
        normalized(
            &checkpoint_format::parse_json(
                &std::fs::read_to_string(node.0.join(".checkpoints/current-head.json")).unwrap(),
            )
            .unwrap()
        )
    );
    assert_eq!(
        last_load_journal_fact(&rust.0),
        last_load_journal_fact(&node.0)
    );
    assert_eq!(
        normalized_json_tree(&rust.0.join(".checkpoints/records"), false),
        normalized_json_tree(&node.0.join(".checkpoints/records"), false)
    );
    assert_eq!(
        normalized_json_tree(&rust.0.join(".checkpoints/objects"), false),
        normalized_json_tree(&node.0.join(".checkpoints/objects"), false)
    );
    assert_eq!(
        normalized(&restore_intent_fact(&rust.0)),
        normalized(&restore_intent_fact(&node.0))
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
    let save = run(
        &temp.0,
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
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn load_cross_root_requires_consent_then_restores() {
    let rust = TempDir::new("load-cross-root-rust");
    let node = TempDir::new("load-cross-root-node");
    initialize(&rust.0, false);
    initialize(&node.0, true);
    for cwd in [&rust.0, &node.0] {
        std::fs::create_dir_all(cwd.join("other")).unwrap();
    }
    let refused = run(&rust.0, &["load", "main", "--root", "./other", "--yes"]);
    assert_eq!(refused.code, 1);
    assert!(refused.stderr.contains("REFUSED [files/root-mismatch]"));
    let args = [
        "load",
        "main",
        "--root",
        "./other",
        "--accept-different-root",
        "--yes",
        "--json",
    ];
    let rust_out = run(&rust.0, &args);
    let node_out = run_js(&node.0, &args);
    assert_eq!(rust_out.code, 0, "{}", rust_out.stderr);
    assert_eq!(node_out.code, 0, "{}", node_out.stderr);
    assert_eq!(normalized(&json(&rust_out)), normalized(&json(&node_out)));
    assert_eq!(
        std::fs::read(rust.0.join("other/one.txt")).unwrap(),
        b"saved\n"
    );
    assert_eq!(
        tree_bytes(&rust.0.join("other")),
        tree_bytes(&node.0.join("other"))
    );
}

#[test]
fn load_files_then_pointer_crash_window_is_reopenable_and_rerunnable() {
    let temp = TempDir::new("load-crash-window");
    initialize(&temp.0, false);
    move_to_side(&temp.0, false);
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
    assert_eq!(current(&temp.0), "side", "pointer must remain unmoved");
    assert!(temp
        .0
        .join(".checkpoints/restore/restore-intent.json")
        .exists());
    let heads: Vec<_> = std::fs::read_dir(temp.0.join(".checkpoints/heads"))
        .unwrap()
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    assert!(heads.iter().any(|name| name.starts_with("pre-load-")));
    let rerun = run(&temp.0, &["load", "main", "--root", "./work", "--yes"]);
    assert_eq!(rerun.code, 0, "{}", rerun.stderr);
    assert_eq!(current(&temp.0), "main");
    assert!(rerun.stdout.starts_with("current head is main\n"));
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
