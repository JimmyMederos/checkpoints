use checkpoint_format::{canonical_bytes, JsonValue};

use super::support::{
    initialize, json, normalized, normalized_json_tree, run, run_crash, run_js, tree_bytes, TempDir,
};

fn field<'a>(value: &'a JsonValue, key: &str) -> &'a JsonValue {
    value.as_object().unwrap().get(key).unwrap()
}

fn take_normalized(value: &JsonValue, cwd: &std::path::Path) -> JsonValue {
    fn replace_hex8(text: &str) -> String {
        let chars: Vec<char> = text.chars().collect();
        let mut out = String::new();
        let mut at = 0;
        while at < chars.len() {
            let mut end = at;
            while end < chars.len() && chars[end].is_ascii_hexdigit() {
                end += 1;
            }
            if end - at == 8 {
                out.push_str("<hex8>");
                at = end;
            } else {
                out.push(chars[at]);
                at += 1;
            }
        }
        out
    }
    fn walk(value: &JsonValue, cwd: &str) -> JsonValue {
        match value {
            JsonValue::Object(object) => JsonValue::Object(
                object
                    .iter()
                    .map(|(key, value)| (key.to_string(), walk(value, cwd)))
                    .collect(),
            ),
            JsonValue::Array(values) => {
                JsonValue::Array(values.iter().map(|value| walk(value, cwd)).collect())
            }
            JsonValue::Str(value) => JsonValue::from(replace_hex8(&value.replace(cwd, "<cwd>"))),
            other => other.clone(),
        }
    }
    walk(&normalized(value), &cwd.display().to_string())
}

fn take_journal_facts(cwd: &std::path::Path) -> Vec<JsonValue> {
    std::fs::read_to_string(cwd.join(".checkpoints/journal.jsonl"))
        .unwrap()
        .lines()
        .map(|line| checkpoint_format::parse_json(line).unwrap())
        .filter(|row| {
            matches!(
                row.as_object()
                    .and_then(|value| value.get("command"))
                    .and_then(JsonValue::as_str),
                Some("fork" | "checkpoint")
            )
        })
        .map(|row| {
            let object = row.as_object().unwrap();
            let snapshot = |key: &str| {
                let snapshot = object.get(key).and_then(JsonValue::as_object).unwrap();
                let mut heads: Vec<_> = snapshot
                    .get("heads")
                    .and_then(JsonValue::as_object)
                    .unwrap()
                    .iter()
                    .map(|(name, value)| {
                        JsonValue::Object(checkpoint_format::JsonObject::from([
                            ("name", JsonValue::from(name)),
                            (
                                "present",
                                JsonValue::Bool(!matches!(value, JsonValue::Null)),
                            ),
                        ]))
                    })
                    .collect();
                heads.sort_by_key(|value| {
                    value
                        .as_object()
                        .and_then(|value| value.get("name"))
                        .and_then(JsonValue::as_str)
                        .unwrap()
                        .to_string()
                });
                JsonValue::Object(checkpoint_format::JsonObject::from([
                    (
                        "current",
                        snapshot.get("current").cloned().unwrap_or(JsonValue::Null),
                    ),
                    ("heads", JsonValue::Array(heads)),
                ]))
            };
            JsonValue::Object(checkpoint_format::JsonObject::from([
                ("command", object.get("command").cloned().unwrap()),
                ("inverse", snapshot("inverse")),
                ("forward", snapshot("forward")),
            ]))
        })
        .collect()
}

fn seed_two(cwd: &std::path::Path, js: bool) {
    let invoke = if js { run_js } else { run };
    std::fs::create_dir_all(cwd.join("work/dir")).unwrap();
    std::fs::write(cwd.join("work/one.txt"), b"one\n").unwrap();
    std::fs::write(cwd.join("work/dir/two.txt"), b"two\n").unwrap();
    assert_eq!(invoke(cwd, &["init", "--project", "wave3"]).code, 0);
    assert_eq!(
        invoke(
            cwd,
            &[
                "save",
                "--files",
                "--root",
                "./work",
                "--store",
                ".checkpoints"
            ]
        )
        .code,
        0
    );
}

#[test]
fn take_real_binary_writes_selected_paths_never_deletes_and_reports_exactly() {
    let temp = TempDir::new("take-happy");
    seed_two(&temp.0, false);
    std::fs::write(temp.0.join("work/one.txt"), b"changed\n").unwrap();
    std::fs::write(temp.0.join("work/extra.txt"), b"extra\n").unwrap();
    let out = run(
        &temp.0,
        &[
            "take", "main", "--root", "./work", "--yes", "--json", "--", "one.txt",
        ],
    );
    assert_eq!(out.code, 0, "{}", out.stderr);
    let payload = json(&out);
    assert_eq!(field(&payload, "deletes"), &JsonValue::Int(0));
    assert_eq!(
        field(&payload, "summary")
            .as_object()
            .unwrap()
            .get("deleted"),
        Some(&JsonValue::Int(0))
    );
    assert_eq!(
        std::fs::read(temp.0.join("work/one.txt")).unwrap(),
        b"one\n"
    );
    assert_eq!(
        std::fs::read(temp.0.join("work/extra.txt")).unwrap(),
        b"extra\n"
    );
    let lines = field(&payload, "lines").as_array().unwrap();
    assert_eq!(lines.len(), 3);
    let rescue = field(&payload, "rescue_head").as_str().unwrap().to_string();
    assert!(rescue.starts_with("pre-take-"));

    let text = run(
        &temp.0,
        &["take", "main", "--root", "./work", "--yes", "--", "one.txt"],
    );
    assert_eq!(text.code, 0, "{}", text.stderr);
    let text_lines: Vec<_> = text.stdout.lines().collect();
    assert_eq!(text_lines.len(), 3);
    assert!(text_lines[0].contains("BEFORE writing anything"));
    assert!(text_lines[1].starts_with("took 0 file(s) from main ("));
    assert_eq!(text_lines[2], "deleted 0 file(s) — a take never deletes");

    let recovered = temp.0.join("recovered");
    std::fs::create_dir(&recovered).unwrap();
    let load_rescue = run(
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
    assert_eq!(load_rescue.code, 0, "{}", load_rescue.stderr);
    assert_eq!(
        std::fs::read(recovered.join("one.txt")).unwrap(),
        b"changed\n"
    );
    assert_eq!(
        std::fs::read(recovered.join("extra.txt")).unwrap(),
        b"extra\n"
    );
}

#[test]
fn take_dry_run_and_unconfirmed_ceremony_change_no_bytes() {
    let temp = TempDir::new("take-dry");
    seed_two(&temp.0, false);
    std::fs::write(temp.0.join("work/one.txt"), b"changed\n").unwrap();
    let before_work = tree_bytes(&temp.0.join("work"));
    let before_store = tree_bytes(&temp.0.join(".checkpoints"));
    let dry = run(
        &temp.0,
        &[
            "take",
            "main",
            "--root",
            "./work",
            "--dry-run",
            "--",
            "one.txt",
        ],
    );
    assert_eq!(dry.code, 0, "{}", dry.stderr);
    assert!(dry
        .stdout
        .ends_with("nothing was changed — this was a dry run\n"));
    assert_eq!(tree_bytes(&temp.0.join("work")), before_work);
    assert_eq!(tree_bytes(&temp.0.join(".checkpoints")), before_store);
    let refused = run(
        &temp.0,
        &["take", "main", "--root", "./work", "--", "one.txt"],
    );
    assert_eq!(refused.code, 1);
    assert!(refused.stderr.contains("ceremony/confirmation-required"));
    let refused_json = run(
        &temp.0,
        &[
            "take", "main", "--root", "./work", "--json", "--", "one.txt",
        ],
    );
    // A person sees the consequence without --json.
    assert!(
        refused.stdout.contains("taking 1 path"),
        "{}",
        refused.stdout
    );
    assert_eq!(refused_json.code, 1);
    assert!(
        refused_json.stdout.contains("\"taking\": 1"),
        "{}",
        refused_json.stdout
    );
    assert_eq!(tree_bytes(&temp.0.join("work")), before_work);
    assert_eq!(tree_bytes(&temp.0.join(".checkpoints")), before_store);
}

#[test]
fn take_selector_refusals_are_exact_and_zero_write() {
    let temp = TempDir::new("take-selectors");
    seed_two(&temp.0, false);
    let before = tree_bytes(&temp.0.join(".checkpoints"));
    let missing = run(
        &temp.0,
        &["take", "main", "--root", "./work", "--yes", "--", "ONE.txt"],
    );
    assert_eq!(missing.code, 1);
    assert!(missing.stderr.contains("take/path-not-in-checkpoint"));
    let missing_json = run(
        &temp.0,
        &[
            "take", "main", "--root", "./work", "--yes", "--json", "--", "ONE.txt",
        ],
    );
    assert!(
        missing.stdout.contains("selector=ONE.txt"),
        "{}",
        missing.stdout
    );
    assert!(missing.stdout.contains("near=["), "{}", missing.stdout);
    assert_eq!(missing_json.code, 1);
    assert!(missing_json.stdout.contains("\"selector\": \"ONE.txt\""));
    assert!(missing_json.stdout.contains("\"near\": ["));
    let absolute = temp.0.join("outside");
    let outside = run(
        &temp.0,
        &[
            "take",
            "main",
            "--root",
            "./work",
            "--yes",
            "--",
            absolute.to_str().unwrap(),
        ],
    );
    assert_eq!(outside.code, 1);
    assert!(outside.stderr.contains("take/path-outside-root"));
    let outside_json = run(
        &temp.0,
        &[
            "take",
            "main",
            "--root",
            "./work",
            "--yes",
            "--json",
            "--",
            absolute.to_str().unwrap(),
        ],
    );
    assert!(outside.stdout.contains("resolved:"), "{}", outside.stdout);
    assert_eq!(outside_json.code, 1);
    assert!(outside_json.stdout.contains("\"resolved\""));
    let boundary = run(
        &temp.0,
        &[
            "take",
            "main",
            "--root",
            "./work",
            "--yes",
            "--",
            ".git/config",
        ],
    );
    assert_eq!(boundary.code, 1);
    assert!(boundary.stderr.contains("take/path-in-boundary"));
    let boundary_json = run(
        &temp.0,
        &[
            "take",
            "main",
            "--root",
            "./work",
            "--yes",
            "--json",
            "--",
            ".git/config",
        ],
    );
    assert!(boundary.stdout.contains("resolved:"), "{}", boundary.stdout);
    assert_eq!(boundary_json.code, 1);
    assert!(boundary_json.stdout.contains("\"resolved\""));
    assert_eq!(tree_bytes(&temp.0.join(".checkpoints")), before);
}

#[test]
fn take_directory_and_whole_tree_selection_leave_unselected_bytes() {
    let temp = TempDir::new("take-subtree");
    seed_two(&temp.0, false);
    std::fs::write(temp.0.join("work/dir/two.txt"), b"changed\n").unwrap();
    std::fs::write(temp.0.join("work/dir/stray.txt"), b"stray\n").unwrap();
    let subtree = run(
        &temp.0,
        &["take", "main", "--root", "./work", "--yes", "--", "dir"],
    );
    assert_eq!(subtree.code, 0, "{}", subtree.stderr);
    assert_eq!(
        std::fs::read(temp.0.join("work/dir/two.txt")).unwrap(),
        b"two\n"
    );
    assert_eq!(
        std::fs::read(temp.0.join("work/dir/stray.txt")).unwrap(),
        b"stray\n"
    );
    let whole = run(
        &temp.0,
        &["take", "main", "--root", "./work", "--yes", "--", "."],
    );
    assert_eq!(whole.code, 0, "{}", whole.stderr);
    assert!(temp.0.join("work/dir/stray.txt").exists());
}

#[test]
fn take_cross_root_consent_alone_is_sufficient_and_same_root_is_not() {
    let temp = TempDir::new("take-cross-root");
    seed_two(&temp.0, false);
    std::fs::create_dir_all(temp.0.join("other")).unwrap();
    let accepted = run(
        &temp.0,
        &[
            "take",
            "main",
            "--root",
            "./other",
            "--accept-different-root",
            "--",
            "one.txt",
        ],
    );
    assert_eq!(accepted.code, 0, "{}", accepted.stderr);
    assert_eq!(
        std::fs::read(temp.0.join("other/one.txt")).unwrap(),
        b"one\n"
    );
    let same = run(
        &temp.0,
        &[
            "take",
            "main",
            "--root",
            "./work",
            "--accept-different-root",
            "--",
            "one.txt",
        ],
    );
    assert_eq!(same.code, 1);
    assert!(same.stderr.contains("ceremony/confirmation-required"));
}

#[test]
fn take_malformed_head_is_record_bad_id_and_zero_write() {
    let temp = TempDir::new("take-bad-head");
    seed_two(&temp.0, false);
    let head_path = temp.0.join(".checkpoints/heads/main.json");
    let mut head = checkpoint_format::parse_json(&std::fs::read_to_string(&head_path).unwrap())
        .unwrap()
        .into_object()
        .unwrap();
    head.set("checkpoint_id", JsonValue::Bool(true));
    std::fs::write(
        &head_path,
        canonical_bytes(&JsonValue::Object(head)).unwrap(),
    )
    .unwrap();
    let before = tree_bytes(&temp.0.join(".checkpoints"));
    let out = run(
        &temp.0,
        &["take", "main", "--root", "./work", "--yes", "--", "one.txt"],
    );
    assert_eq!(out.code, 1);
    assert!(out
        .stderr
        .starts_with("REFUSED [record/bad-id] not a checkpoint id: true"));
    assert_eq!(tree_bytes(&temp.0.join(".checkpoints")), before);
}

#[test]
fn take_checkpoint_without_files_lane_refuses_without_motion() {
    let temp = TempDir::new("take-no-files");
    std::fs::create_dir_all(&temp.0).unwrap();
    assert_eq!(run(&temp.0, &["init", "--project", "wave3"]).code, 0);
    let publisher = checkpoint_store::Publisher::open(&temp.0.join(".checkpoints")).unwrap();
    checkpoint_store::checkpoint(
        &publisher,
        "wave3",
        "root",
        || 1_767_225_600_000,
        &checkpoint_store::CheckpointArgs::new(vec![], "2026-08-25T12:00:00.000Z"),
    )
    .unwrap();
    let before = tree_bytes(&temp.0.join(".checkpoints"));
    let out = run(&temp.0, &["take", "main", "--yes", "--", "one.txt"]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("take/no-files-lane"));
    assert_eq!(tree_bytes(&temp.0.join(".checkpoints")), before);
}

#[test]
#[ignore = "intentionally diverges from the retired JS engine: rescue heads carry rescue: true"]
fn take_compiled_rust_and_frozen_node_match_payload_and_durable_state() {
    let rust = TempDir::new("take-rust-twin");
    let node = TempDir::new("take-node-twin");
    seed_two(&rust.0, false);
    seed_two(&node.0, true);
    for cwd in [&rust.0, &node.0] {
        std::fs::write(cwd.join("work/one.txt"), b"changed\n").unwrap();
        std::fs::write(cwd.join("work/extra.txt"), b"extra\n").unwrap();
    }
    let args = [
        "take", "main", "--root", "./work", "--yes", "--json", "--", "one.txt",
    ];
    let rust_out = run(&rust.0, &args);
    let node_out = run_js(&node.0, &args);
    assert_eq!(rust_out.code, 0, "{}", rust_out.stderr);
    assert_eq!(node_out.code, 0, "{}", node_out.stderr);
    assert_eq!(
        take_normalized(&json(&rust_out), &rust.0),
        take_normalized(&json(&node_out), &node.0)
    );
    assert_eq!(
        tree_bytes(&rust.0.join("work")),
        tree_bytes(&node.0.join("work"))
    );
    assert_eq!(
        normalized_json_tree(&rust.0.join(".checkpoints/heads"), true),
        normalized_json_tree(&node.0.join(".checkpoints/heads"), true)
    );
    assert_eq!(
        normalized_json_tree(&rust.0.join(".checkpoints/records"), false),
        normalized_json_tree(&node.0.join(".checkpoints/records"), false)
    );
    assert_eq!(
        normalized_json_tree(&rust.0.join(".checkpoints/objects"), false),
        normalized_json_tree(&node.0.join(".checkpoints/objects"), false)
    );
    assert_eq!(take_journal_facts(&rust.0), take_journal_facts(&node.0));
}

#[test]
fn take_restore_crash_seam_leaves_truthful_intent_and_blocks_reentry() {
    let temp = TempDir::new("take-crash");
    seed_two(&temp.0, false);
    std::fs::write(temp.0.join("work/one.txt"), b"changed\n").unwrap();
    let killed = run_crash(
        &temp.0,
        "restore:rescued-nothing-deleted",
        &["take", "main", "--root", "./work", "--yes", "--", "one.txt"],
    );
    assert_ne!(killed.code, 0);
    assert!(temp
        .0
        .join(".checkpoints/restore/restore-intent.json")
        .exists());
    let blocked = run(
        &temp.0,
        &["take", "main", "--root", "./work", "--yes", "--", "one.txt"],
    );
    assert_eq!(blocked.code, 1);
    assert!(blocked
        .stderr
        .contains("restore/incomplete-restore-present"));
}

#[test]
fn take_open_argv_and_separator_order_are_exact() {
    let empty = TempDir::new("take-open");
    let no_store = run(&empty.0, &["take"]);
    assert_eq!(no_store.code, 1);
    assert!(no_store.stderr.contains("cli/no-project"));
    initialize(&empty.0, false);
    let before = tree_bytes(&empty.0.join(".checkpoints"));
    let bad_key = run(
        &empty.0,
        &[
            "take",
            "main",
            "--key-file",
            "/definitely/absent",
            "--yes",
            "--",
            "one.txt",
        ],
    );
    assert_eq!(bad_key.code, 1);
    assert_eq!(tree_bytes(&empty.0.join(".checkpoints")), before);
    let no_paths = run(&empty.0, &["take", "main", "one.txt", "--yes"]);
    assert_eq!(no_paths.code, 1);
    assert!(no_paths.stderr.contains("take/no-paths"));
    let flag_as_path = run(
        &empty.0,
        &["take", "main", "--root", "./work", "--yes", "--", "--json"],
    );
    assert_eq!(flag_as_path.code, 1);
    assert!(flag_as_path.stderr.contains("take/path-not-in-checkpoint"));
    let empty_paths = run(&empty.0, &["take", "main", "--yes", "--", " ", "\\"]);
    assert_eq!(empty_paths.code, 1);
    let empty_paths_json = run(
        &empty.0,
        &["take", "main", "--yes", "--json", "--", " ", "\\"],
    );
    assert!(
        empty_paths.stdout.contains("given:"),
        "{}",
        empty_paths.stdout
    );
    assert_eq!(empty_paths_json.code, 1);
    assert!(empty_paths_json.stdout.contains("\"given\": ["));
}
