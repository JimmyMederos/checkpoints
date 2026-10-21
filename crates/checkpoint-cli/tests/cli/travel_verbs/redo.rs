use checkpoint_format::{JsonObject, JsonValue};

use super::support::{copy_tree, direct_save, direct_store, run, run_js, TempDir, World};

#[test]
fn redo_immediately_after_undo_recreates_a_fork() {
    let world = World::new("redo-fork");
    assert_eq!(world.run(&["fork", "main", "side", "--yes"]).code, 0);
    let before = world.head("side").unwrap();
    assert_eq!(world.run(&["undo"]).code, 0);
    assert!(world.head("side").is_none());
    let result = world.json(&["redo", "--json"]);
    let object = result.as_object().unwrap();
    assert_eq!(object.len(), 4);
    assert_eq!(object.get("target_seq"), Some(&JsonValue::Int(2)));
    assert!(object.get("command").is_none());
    assert_eq!(object.get("notices"), Some(&JsonValue::Array(Vec::new())));
    let after = world.head("side").unwrap();
    for key in ["name", "checkpoint_id", "promoted", "forked_from"] {
        assert_eq!(
            before.as_object().unwrap().get(key),
            after.as_object().unwrap().get(key)
        );
    }
}

#[test]
fn redo_refuses_yes_and_dry_run_and_mutates_nothing() {
    let world = World::new("redo-ignored-flags");
    assert_eq!(world.run(&["fork", "main", "side", "--yes"]).code, 0);
    assert_eq!(world.run(&["undo"]).code, 0);
    assert!(world.head("side").is_none());

    // redo takes neither flag; a "--dry-run" that redid would be a lie.
    let result = world.run(&["redo", "--yes", "--dry-run", "--json"]);
    assert_eq!(result.code, 2, "{}", result.stderr);
    assert!(world.head("side").is_none(), "a refused redo redid");
    let result = world.run(&["redo", "--json"]);
    assert_eq!(result.code, 0, "{}", result.stderr);
    assert!(world.head("side").is_some());
}

#[test]
fn redo_fork_load_recreates_head_and_current_boundary() {
    let world = World::new("redo-fork-load");
    assert_eq!(
        world
            .run(&["fork", "main", "playing", "--load", "--yes"])
            .code,
        0
    );
    assert_eq!(world.run(&["undo"]).code, 0);
    assert_eq!(world.current().as_deref(), Some("main"));
    let result = world.json(&["redo", "--json"]);
    let applied = result
        .as_object()
        .and_then(|value| value.get("receipt"))
        .and_then(JsonValue::as_object)
        .and_then(|value| value.get("applied"))
        .and_then(JsonValue::as_array)
        .unwrap();
    assert!(applied.iter().any(|row| row.as_object().is_some_and(|row| {
        row.get("head") == Some(&JsonValue::from("playing"))
            && row.get("action") == Some(&JsonValue::from("created"))
    })));
    assert!(applied.iter().any(|row| row.as_object().is_some_and(|row| {
        row.get("head") == Some(&JsonValue::from("playing"))
            && row.get("action") == Some(&JsonValue::from("loaded"))
    })));
    assert_eq!(world.current().as_deref(), Some("playing"));
}

#[test]
fn redo_delete_removes_the_recreated_exact_head() {
    let world = World::new("redo-delete");
    assert_eq!(world.run(&["fork", "main", "team/side", "--yes"]).code, 0);
    assert_eq!(world.run(&["delete", "team/side"]).code, 0);
    assert_eq!(world.run(&["undo"]).code, 0);
    assert!(world.head("team/side").is_some());
    assert_eq!(world.run(&["redo"]).code, 0);
    assert!(world.head("team/side").is_none());
}

#[test]
fn redo_overwrite_restores_displaced_head_and_rescue_as_one_snapshot() {
    let world = World::new("redo-overwrite");
    assert_eq!(world.run(&["fork", "main", "side", "--yes"]).code, 0);
    std::fs::write(world.cwd.join("work/one.txt"), b"two\n").unwrap();
    assert_eq!(
        world
            .run(&[
                "save",
                "--files",
                "--root",
                "./work",
                "--store",
                ".checkpoints"
            ])
            .code,
        0
    );
    let overwritten = world.json(&["overwrite", "side", "main", "--yes", "--json"]);
    let rescue = overwritten
        .as_object()
        .and_then(|value| value.get("rescue_head"))
        .and_then(JsonValue::as_object)
        .and_then(|value| value.get("name"))
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    assert_eq!(world.run(&["undo"]).code, 0);
    assert!(world.head(&rescue).is_none());
    let redone = world.json(&["redo", "--json"]);
    let applied = redone
        .as_object()
        .and_then(|value| value.get("receipt"))
        .and_then(JsonValue::as_object)
        .and_then(|value| value.get("applied"))
        .and_then(JsonValue::as_array)
        .unwrap();
    assert!(applied.iter().any(|row| row.as_object().is_some_and(|row| {
        row.get("head") == Some(&JsonValue::from("side"))
            && row.get("action") == Some(&JsonValue::from("moved"))
    })));
    assert!(applied.iter().any(|row| row.as_object().is_some_and(|row| {
        row.get("head") == Some(&JsonValue::from(rescue.as_str()))
            && row.get("action") == Some(&JsonValue::from("created"))
    })));
    assert!(world.head(&rescue).is_some());
}

#[test]
fn redo_retired_forward_target_refuses_without_mutating_surviving_state() {
    let world = World::new("redo-retired-cli");
    assert_eq!(world.run(&["fork", "main", "side", "--yes"]).code, 0);
    let id = world
        .head("side")
        .and_then(|head| head.as_object().unwrap().get("checkpoint_id").cloned())
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap();
    assert_eq!(world.run(&["undo"]).code, 0);
    std::fs::remove_file(
        world
            .cwd
            .join(".checkpoints/records")
            .join(&id[..2])
            .join(format!("{id}.json")),
    )
    .unwrap();
    let before = world.mutable_bytes();
    let refused = world.run(&["redo", "--json"]);
    assert_eq!(refused.code, 1);
    assert!(refused
        .stderr
        .starts_with("REFUSED [rewind/retired-checkpoint]"));
    assert_eq!(world.mutable_bytes(), before);
}

#[test]
fn redo_resurrection_provenance_reaches_the_compiled_cli() {
    let (_temp, cwd, store) = direct_store("redo-provenance-cli");
    let env = || {
        JsonValue::Object(JsonObject::from([
            ("capture_id", JsonValue::from("shared-capture")),
            ("captured_at", JsonValue::from("2026-08-17T20:00:00.000Z")),
            ("entries", JsonValue::Array(Vec::new())),
        ]))
    };
    direct_save(&store, "2026-08-17T20:10:00.000Z", "env", env());
    direct_save(&store, "2026-08-17T20:20:00.000Z", "env", env());
    let store_arg = store.to_string_lossy();
    assert_eq!(run(&cwd, &["--store", &store_arg, "undo"]).code, 0);
    let outcome = run(&cwd, &["--store", &store_arg, "redo", "--json"]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let payload = checkpoint_format::parse_json(outcome.stdout.trim()).unwrap();
    let notices = payload
        .as_object()
        .and_then(|value| value.get("notices"))
        .and_then(JsonValue::as_array)
        .unwrap();
    assert_eq!(
        notices
            .iter()
            .filter_map(|notice| notice.as_object()?.get("code")?.as_str())
            .collect::<Vec<_>>(),
        vec!["env/capture-unreadable", "env/capture-reused"]
    );
    assert!(notices.iter().all(|notice| {
        notice.as_object().and_then(|notice| notice.get("head")) == Some(&JsonValue::from("main"))
    }));
}

#[test]
fn redo_stale_after_intervening_command_is_exact_and_zero_write() {
    let world = World::new("redo-stale-cli");
    assert_eq!(world.run(&["fork", "main", "old", "--yes"]).code, 0);
    assert_eq!(world.run(&["undo"]).code, 0);
    assert_eq!(world.run(&["fork", "main", "new", "--yes"]).code, 0);
    let before = world.mutable_bytes();
    let refused = world.run(&["redo", "--json"]);
    assert_eq!(refused.code, 1);
    assert!(refused.stderr.starts_with(
        "REFUSED [redo/stale] 1 command(s) have run since that undo — redoing \"fork of main into \"old\"\" would move off fork of main into \"new\" and leave it with no head; here is the history, choose deliberately\n"
    ), "{}", refused.stderr);
    // This run is --json: the detail is in the envelope on stdout.
    assert!(refused
        .stdout
        .contains("\"would_reapply\": \"fork of main into \\\"old\\\"\""));
    assert!(refused
        .stdout
        .contains("\"would_discard\": \"fork of main into \\\"new\\\"\""));
    assert!(refused.stdout.contains("\"intervening\": ["));
    let human = world.run(&["redo"]);
    assert_eq!(human.code, 1);
    assert!(
        human
            .stdout
            .contains("would_reapply: fork of main into \"old\""),
        "{}",
        human.stdout
    );
    assert!(
        human
            .stdout
            .contains("would_discard: fork of main into \"new\""),
        "{}",
        human.stdout
    );
    assert!(human.stdout.contains("intervening:"), "{}", human.stdout);
    assert_eq!(world.mutable_bytes(), before);
}

#[test]
fn redo_nothing_refuses_with_exact_exit_and_no_mutation() {
    let world = World::new("redo-nothing");
    let before = world.mutable_bytes();
    let refused = world.run(&["redo", "--json"]);
    assert_eq!(refused.code, 1);
    assert_eq!(
        refused.stderr,
        "REFUSED [redo/nothing-to-redo] there is nothing to redo in this store\n"
    );
    assert_eq!(world.mutable_bytes(), before);
}

fn redo_fixture(forward: Option<JsonValue>) -> (TempDir, std::path::PathBuf) {
    let temp = TempDir::new("redo-forged");
    let cwd = temp.0.join("box");
    std::fs::create_dir_all(cwd.join(".checkpoints/heads")).unwrap();
    std::fs::create_dir_all(cwd.join(".checkpoints/records")).unwrap();
    std::fs::create_dir_all(cwd.join(".checkpoints/objects")).unwrap();
    std::fs::create_dir_all(cwd.join(".checkpoints/tmp")).unwrap();
    checkpoint_store::init_store(
        &cwd.join(".checkpoints"),
        "redo-forged",
        "redo-forged",
        || 1_787_000_000_000,
    )
    .unwrap();
    let mut command = JsonObject::from([
        ("seq", JsonValue::Int(1)),
        ("ts", JsonValue::from("2026-08-27T00:00:00.000Z")),
        ("kind", JsonValue::from("command")),
        ("command", JsonValue::from("manual")),
        ("summary", JsonValue::from("manual command")),
        (
            "inverse",
            JsonValue::Object(JsonObject::from([(
                "heads",
                JsonValue::Object(JsonObject::new()),
            )])),
        ),
    ]);
    if let Some(forward) = forward {
        command.set("forward", forward);
    }
    let undo = JsonValue::Object(JsonObject::from([
        ("seq", JsonValue::Int(2)),
        ("ts", JsonValue::from("2026-08-27T00:00:01.000Z")),
        ("kind", JsonValue::from("undo")),
        ("target_seq", JsonValue::Int(1)),
        ("command", JsonValue::from("manual")),
        ("summary", JsonValue::from("undo: manual command")),
    ]));
    let journal = cwd.join(".checkpoints/journal.jsonl");
    std::fs::write(
        journal,
        format!(
            "{}\n{}\n",
            checkpoint_format::canonicalize(&JsonValue::Object(command)).unwrap(),
            checkpoint_format::canonicalize(&undo).unwrap()
        ),
    )
    .unwrap();
    (temp, cwd)
}

#[test]
fn redo_not_replayable_and_malformed_forward_refuse_without_writes() {
    let (_temp, cwd) = redo_fixture(None);
    let journal = cwd.join(".checkpoints/journal.jsonl");
    let before = std::fs::read(&journal).unwrap();
    let refused = run(&cwd, &["redo", "--json"]);
    assert_eq!(refused.code, 1);
    assert!(refused.stderr.starts_with("REFUSED [redo/not-replayable]"));
    assert_eq!(std::fs::read(&journal).unwrap(), before);

    let (_temp, cwd) = redo_fixture(Some(JsonValue::Array(Vec::new())));
    let journal = cwd.join(".checkpoints/journal.jsonl");
    let before = std::fs::read(&journal).unwrap();
    let refused = run(&cwd, &["redo", "--json"]);
    assert_eq!(refused.code, 1);
    assert!(refused.stderr.starts_with("REFUSED [journal/bad-row]"));
    assert_eq!(std::fs::read(&journal).unwrap(), before);
}

#[test]
fn redo_text_and_journal_row_are_exactly_projected() {
    let world = World::new("redo-text");
    assert_eq!(world.run(&["fork", "main", "side", "--yes"]).code, 0);
    assert_eq!(world.run(&["undo"]).code, 0);
    let output = world.run(&["redo"]);
    assert_eq!(output.code, 0, "{}", output.stderr);
    assert!(output
        .stdout
        .starts_with("redone: fork of main into \"side\" ("));
    assert!(output.stdout.contains(" ago)\nreceipt: {\"applied\":"));
    let last = world.journal_rows().pop().unwrap();
    let row = last.as_object().unwrap();
    assert_eq!(row.get("kind"), Some(&JsonValue::from("redo")));
    assert_eq!(row.get("command"), Some(&JsonValue::from("fork")));
    assert_eq!(row.get("target_seq"), Some(&JsonValue::Int(2)));
    assert!(row.get("inverse").is_none());
    assert!(row.get("forward").is_none());
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn redo_compiled_rust_and_frozen_node_match_normalized_durable_journey() {
    let source = TempDir::new("redo-diff-source");
    let rust = TempDir::new("redo-diff-rust");
    let node = TempDir::new("redo-diff-node");
    let source_cwd = source.0.join("box");
    std::fs::create_dir_all(source_cwd.join("work")).unwrap();
    std::fs::write(source_cwd.join("work/one.txt"), b"one\n").unwrap();
    for args in [
        vec!["init", "--project", "redo-diff"],
        vec![
            "save",
            "--files",
            "--root",
            "./work",
            "--store",
            ".checkpoints",
        ],
        vec!["fork", "main", "side", "--load", "--yes"],
        vec!["undo"],
    ] {
        let output = run_js(&source_cwd, &args);
        assert_eq!(output.code, 0, "{}", output.stderr);
    }
    let rust_cwd = rust.0.join("box");
    let node_cwd = node.0.join("box");
    copy_tree(&source_cwd, &rust_cwd);
    copy_tree(&source_cwd, &node_cwd);
    let rust_out = run(&rust_cwd, &["redo", "--json"]);
    let node_out = run_js(&node_cwd, &["redo", "--json"]);
    assert_eq!(rust_out.code, 0, "{}", rust_out.stderr);
    assert_eq!(node_out.code, 0, "{}", node_out.stderr);
    let rust_payload = checkpoint_format::parse_json(rust_out.stdout.trim()).unwrap();
    let node_payload = checkpoint_format::parse_json(node_out.stdout.trim()).unwrap();
    let normalize = |value: &JsonValue| {
        let row = value.as_object().unwrap();
        JsonObject::from([
            (
                "summary",
                JsonValue::from(
                    row.get("reapplied")
                        .and_then(JsonValue::as_str)
                        .and_then(|value| value.rsplit_once(" (").map(|pair| pair.0))
                        .unwrap(),
                ),
            ),
            ("target_seq", row.get("target_seq").unwrap().clone()),
            ("receipt", row.get("receipt").unwrap().clone()),
            ("notices", row.get("notices").unwrap().clone()),
        ])
    };
    assert_eq!(normalize(&rust_payload), normalize(&node_payload));
    for subtree in ["records", "objects"] {
        assert_eq!(
            super::support::tree_bytes(&rust_cwd.join(".checkpoints").join(subtree)),
            super::support::tree_bytes(&node_cwd.join(".checkpoints").join(subtree)),
            "{subtree}"
        );
    }
    let head_facts = |cwd: &std::path::Path| {
        super::support::tree_bytes(&cwd.join(".checkpoints/heads"))
            .into_iter()
            .map(|(name, bytes)| {
                let value = checkpoint_format::parse_json_bytes(&bytes).unwrap();
                let head = value.as_object().unwrap();
                (
                    name,
                    JsonObject::from([
                        ("name", head.get("name").unwrap().clone()),
                        ("checkpoint_id", head.get("checkpoint_id").unwrap().clone()),
                        ("promoted", head.get("promoted").unwrap().clone()),
                        ("forked_from", head.get("forked_from").unwrap().clone()),
                    ]),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    assert_eq!(head_facts(&rust_cwd), head_facts(&node_cwd));
    let current_name = |cwd: &std::path::Path| {
        let bytes = std::fs::read(cwd.join(".checkpoints/current-head.json")).unwrap();
        checkpoint_format::parse_json_bytes(&bytes)
            .unwrap()
            .as_object()
            .and_then(|value| value.get("name"))
            .cloned()
    };
    assert_eq!(current_name(&rust_cwd), current_name(&node_cwd));
    let journal_fact = |cwd: &std::path::Path| {
        let text = std::fs::read_to_string(cwd.join(".checkpoints/journal.jsonl")).unwrap();
        let value = checkpoint_format::parse_json(text.lines().last().unwrap()).unwrap();
        let row = value.as_object().unwrap();
        JsonObject::from([
            ("kind", row.get("kind").unwrap().clone()),
            ("target_seq", row.get("target_seq").unwrap().clone()),
            ("command", row.get("command").unwrap().clone()),
            ("summary", row.get("summary").unwrap().clone()),
            ("receipt", row.get("receipt").unwrap().clone()),
        ])
    };
    assert_eq!(journal_fact(&rust_cwd), journal_fact(&node_cwd));
}
