use checkpoint_format::JsonValue;
use checkpoint_store::{HeadStore, MoveOptions, Publisher};

use super::support::{
    copy_tree, direct_save, direct_store, run, run_js, simple_payload, TempDir, World, FIXED_MS,
};

#[test]
fn undo_and_escalation_apply_exactly_one_command() {
    let world = World::new("undo-escalation");
    assert_eq!(world.run(&["fork", "main", "one", "--yes"]).code, 0);
    assert_eq!(world.run(&["fork", "main", "two", "--yes"]).code, 0);

    let first = world.run(&["undo", "--json"]);
    assert_eq!(first.code, 0, "{}", first.stderr);
    assert!(world.head("two").is_none());
    assert!(world.head("one").is_some());

    let refused = world.run(&["undo", "--json"]);
    assert_eq!(refused.code, 1);
    assert!(refused.stderr.starts_with(
        "REFUSED [undo/escalate-to-journal] you are reversing multiple acts — here is the history, choose deliberately\n"
    ));
    // This run is --json: the detail is in the envelope on stdout.
    assert!(refused.stdout.contains("\"picker\": ["));
    assert!(refused.stdout.contains("\"command\": \"fork\""));
    assert!(refused.stdout.contains(
        "\"why\": \"undo is a safety net, not a history-navigation mechanism; the heavy surface (load / fork / overwrite) is the real one\""
    ));
    // And in plain text: the history the operator must choose from.
    let human = world.run(&["undo"]);
    assert_eq!(human.code, 1);
    assert!(human.stdout.contains("command=fork"), "{}", human.stdout);
    assert!(
        human
            .stdout
            .contains("undo is a safety net, not a history-navigation mechanism"),
        "{}",
        human.stdout
    );
    assert!(
        world.head("one").is_some(),
        "refusal mutated the older head"
    );

    let escalated = world.run(&["undo", "--escalate", "--json"]);
    assert_eq!(escalated.code, 0, "{}", escalated.stderr);
    assert!(world.head("one").is_none());
}

#[test]
fn undo_refuses_yes_and_dry_run_and_mutates_nothing() {
    let world = World::new("undo-ignored-flags");
    assert_eq!(world.run(&["fork", "main", "side", "--yes"]).code, 0);

    // undo takes neither flag; a "--dry-run" that undid would be a lie.
    let result = world.run(&["undo", "--yes", "--dry-run", "--json"]);
    assert_eq!(result.code, 2, "{}", result.stderr);
    assert!(world.head("side").is_some(), "a refused undo undid");
    let result = world.run(&["undo", "--json"]);
    assert_eq!(result.code, 0, "{}", result.stderr);
    assert!(world.head("side").is_none());
}

#[test]
fn undo_fork_load_restores_current_and_deletes_created_head() {
    let world = World::new("undo-fork-load");
    assert_eq!(
        world
            .run(&["fork", "main", "playing", "--load", "--yes"])
            .code,
        0
    );
    assert_eq!(world.current().as_deref(), Some("playing"));
    let result = world.json(&["undo", "--json"]);
    let object = result.as_object().unwrap();
    assert_eq!(object.len(), 5);
    assert_eq!(object.get("command"), Some(&JsonValue::from("fork")));
    assert_eq!(object.get("notices"), Some(&JsonValue::Array(Vec::new())));
    let receipt = object
        .get("receipt")
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(receipt.get("current"), Some(&JsonValue::from("main")));
    assert!(world.head("playing").is_none());
    assert_eq!(world.current().as_deref(), Some("main"));
}

#[test]
fn undo_delete_recreates_the_exact_head() {
    let world = World::new("undo-delete");
    assert_eq!(world.run(&["fork", "main", "side", "--yes"]).code, 0);
    let before = world.head("side").unwrap();
    assert_eq!(world.run(&["delete", "side"]).code, 0);
    assert!(world.head("side").is_none());
    assert_eq!(world.run(&["undo"]).code, 0);
    let after = world.head("side").unwrap();
    for key in ["name", "checkpoint_id", "promoted", "forked_from"] {
        assert_eq!(
            before.as_object().unwrap().get(key),
            after.as_object().unwrap().get(key),
            "{key}"
        );
    }
}

#[test]
fn undo_delete_recreates_a_slash_name_at_its_canonical_encoded_path() {
    let world = World::new("undo-delete-slash");
    assert_eq!(world.run(&["fork", "main", "team/side", "--yes"]).code, 0);
    assert_eq!(world.run(&["delete", "team/side"]).code, 0);
    assert_eq!(world.run(&["undo"]).code, 0);
    assert!(world.head("team/side").is_some());
    assert!(world
        .cwd
        .join(".checkpoints/heads/team%2Fside.json")
        .is_file());
}

#[test]
fn undo_overwrite_restores_displaced_head_and_removes_rescue() {
    let world = World::new("undo-overwrite");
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
    assert!(world.head(&rescue).is_some());
    let undo = world.json(&["undo", "--json"]);
    let applied = undo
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
            && row.get("action") == Some(&JsonValue::from("deleted"))
    })));
    assert!(world.head(&rescue).is_none());
}

#[test]
fn undo_rewound_save_restores_head_and_removes_rescue_through_binary() {
    let (_temp, cwd, store) = direct_store("undo-rewound-save-cli");
    let first = direct_save(&store, "t1", "files", simple_payload("one"));
    direct_save(&store, "t2", "files", simple_payload("two"));
    let publisher = Publisher::open(&store).unwrap();
    HeadStore::new(&publisher)
        .with_now_epoch_ms(|| FIXED_MS)
        .move_head(
            "main",
            first.record.id().as_str(),
            &MoveOptions {
                reason: "manual-rewind",
            },
        )
        .unwrap();
    let saved = direct_save(&store, "t3", "files", simple_payload("three"));
    let rescue = saved.rescue_head.expect("rewound-save rescue");
    assert!(store.join("heads").join(format!("{rescue}.json")).exists());
    let store_arg = store.to_string_lossy();
    let outcome = run(&cwd, &["--store", &store_arg, "undo", "--json"]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let payload = checkpoint_format::parse_json(outcome.stdout.trim()).unwrap();
    let applied = payload
        .as_object()
        .and_then(|value| value.get("receipt"))
        .and_then(JsonValue::as_object)
        .and_then(|value| value.get("applied"))
        .and_then(JsonValue::as_array)
        .unwrap();
    assert!(applied.iter().any(|row| row.as_object().is_some_and(|row| {
        row.get("head") == Some(&JsonValue::from("main"))
            && row.get("action") == Some(&JsonValue::from("moved"))
    })));
    assert!(applied.iter().any(|row| row.as_object().is_some_and(|row| {
        row.get("head") == Some(&JsonValue::from(rescue.as_str()))
            && row.get("action") == Some(&JsonValue::from("deleted"))
    })));
    assert!(!store.join("heads").join(format!("{rescue}.json")).exists());
}

#[test]
fn undo_retired_target_refuses_through_binary_without_mutating_any_survivor() {
    let (_temp, cwd, store) = direct_store("undo-retired-cli");
    let first = direct_save(&store, "t1", "files", simple_payload("one"));
    direct_save(&store, "t2", "files", simple_payload("two"));
    let id = first.record.id().into_string();
    std::fs::remove_file(
        store
            .join("records")
            .join(&id[..2])
            .join(format!("{id}.json")),
    )
    .unwrap();
    let heads_before = super::support::tree_bytes(&store.join("heads"));
    let current_before = std::fs::read(store.join("current-head.json")).unwrap();
    let journal_before = std::fs::read(store.join("journal.jsonl")).unwrap();
    let records_before = super::support::tree_bytes(&store.join("records"));
    let objects_before = super::support::tree_bytes(&store.join("objects"));
    let store_arg = store.to_string_lossy();
    let refused = run(&cwd, &["--store", &store_arg, "undo", "--json"]);
    assert_eq!(refused.code, 1);
    assert!(refused
        .stderr
        .starts_with("REFUSED [rewind/retired-checkpoint]"));
    assert_eq!(
        super::support::tree_bytes(&store.join("heads")),
        heads_before
    );
    assert_eq!(
        std::fs::read(store.join("current-head.json")).unwrap(),
        current_before
    );
    assert_eq!(
        std::fs::read(store.join("journal.jsonl")).unwrap(),
        journal_before
    );
    assert_eq!(
        super::support::tree_bytes(&store.join("records")),
        records_before
    );
    assert_eq!(
        super::support::tree_bytes(&store.join("objects")),
        objects_before
    );
}

#[test]
fn undo_resurrection_notices_reach_json_from_history_owner() {
    let (_temp, cwd, store) = direct_store("undo-provenance-cli");
    let env = || {
        JsonValue::Object(checkpoint_format::JsonObject::from([
            ("capture_id", JsonValue::from("shared-capture")),
            ("captured_at", JsonValue::from("2026-08-17T20:00:00.000Z")),
            ("entries", JsonValue::Array(Vec::new())),
        ]))
    };
    direct_save(&store, "2026-08-17T20:10:00.000Z", "env", env());
    direct_save(&store, "2026-08-17T20:20:00.000Z", "env", env());
    let store_arg = store.to_string_lossy();
    assert_eq!(
        run(&cwd, &["--store", &store_arg, "delete", "main", "--force"]).code,
        0
    );
    let outcome = run(&cwd, &["--store", &store_arg, "undo", "--json"]);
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
fn undo_loads_key_before_travel_and_invalid_key_leaves_everything_untouched() {
    let world = World::new("undo-key-order");
    assert_eq!(world.run(&["fork", "main", "side", "--yes"]).code, 0);
    let before = world.mutable_bytes();
    let refused = world.run(&[
        "undo",
        "--key-file",
        "/definitely/missing/checkpoint-wave2-key",
    ]);
    assert_eq!(refused.code, 1);
    #[cfg(not(windows))]
    assert!(refused.stderr.contains("No such file") || refused.stderr.contains("os error"));
    // Windows spells ERROR_PATH_NOT_FOUND (3) its own way; exact, not a
    // loosening of the Linux assertion above.
    #[cfg(windows)]
    assert!(
        refused.stderr.contains(
            "code: 3, kind: NotFound, message: \"The system cannot find the path specified.\""
        ),
        "{}",
        refused.stderr
    );
    assert_eq!(world.mutable_bytes(), before);
}

#[test]
fn undo_nothing_and_irreversible_refuse_without_mutation() {
    let empty = TempDir::new("undo-empty");
    let cwd = empty.0.join("box");
    std::fs::create_dir_all(&cwd).unwrap();
    assert_eq!(run(&cwd, &["init", "--project", "empty"]).code, 0);
    let before = std::fs::read(cwd.join(".checkpoints/journal.jsonl")).unwrap_or_default();
    let nothing = run(&cwd, &["undo", "--json"]);
    assert_eq!(nothing.code, 1);
    assert!(nothing.stderr.contains("REFUSED [undo/nothing-to-undo]"));
    assert_eq!(
        std::fs::read(cwd.join(".checkpoints/journal.jsonl")).unwrap_or_default(),
        before
    );

    let world = World::new("undo-irreversible");
    let journal = world.cwd.join(".checkpoints/journal.jsonl");
    std::fs::write(
        &journal,
        b"{\"command\":\"manual\",\"kind\":\"command\",\"seq\":99,\"summary\":\"manual act\",\"ts\":\"2026-08-27T00:00:00.000Z\"}\n",
    )
    .unwrap();
    let bytes = std::fs::read(&journal).unwrap();
    let refused = world.run(&["undo", "--json"]);
    assert_eq!(refused.code, 1);
    assert!(refused.stderr.contains("REFUSED [undo/irreversible]"));
    assert_eq!(std::fs::read(&journal).unwrap(), bytes);
}

fn malformed_command(inverse_heads: checkpoint_format::JsonObject) -> JsonValue {
    JsonValue::Object(checkpoint_format::JsonObject::from([
        ("seq", JsonValue::Int(99)),
        ("ts", JsonValue::from("2026-08-27T00:00:00.000Z")),
        ("kind", JsonValue::from("command")),
        ("command", JsonValue::from("forged")),
        ("summary", JsonValue::from("forged malformed snapshot")),
        (
            "inverse",
            JsonValue::Object(checkpoint_format::JsonObject::from([
                ("heads", JsonValue::Object(inverse_heads)),
                ("current", JsonValue::from("main")),
            ])),
        ),
    ]))
}

#[test]
fn undo_malformed_created_target_keeps_heads_current_and_journal_byte_exact() {
    let world = World::new("undo-bad-created-cli");
    let main_id = world
        .head("main")
        .and_then(|head| head.as_object().unwrap().get("checkpoint_id").cloned())
        .unwrap();
    let valid_first = JsonValue::Object(checkpoint_format::JsonObject::from([
        ("name", JsonValue::from("aaa-valid-first")),
        ("checkpoint_id", main_id),
        ("promoted", JsonValue::Bool(false)),
    ]));
    let malformed_later = JsonValue::Object(checkpoint_format::JsonObject::from([
        ("name", JsonValue::from("zzz-malformed")),
        ("checkpoint_id", JsonValue::Array(Vec::new())),
        ("promoted", JsonValue::Bool(false)),
    ]));
    world.append_journal(&malformed_command(checkpoint_format::JsonObject::from([
        ("aaa-valid-first", valid_first),
        ("zzz-malformed", malformed_later),
    ])));
    let before = world.mutable_bytes();
    let refused = world.run(&["undo", "--json"]);
    assert_eq!(refused.code, 1);
    assert_eq!(
        refused.stderr,
        "REFUSED [record/bad-id] not a checkpoint id: \n"
    );
    let envelope = checkpoint_format::parse_json(&refused.stdout).unwrap();
    assert_eq!(
        envelope.as_object().unwrap().get("details"),
        checkpoint_format::parse_json("{\"id\": []}").ok().as_ref()
    );
    assert_eq!(world.mutable_bytes(), before);
}

#[test]
fn undo_malformed_moved_target_keeps_heads_current_and_journal_byte_exact() {
    let world = World::new("undo-bad-moved-cli");
    assert_eq!(world.run(&["fork", "main", "side", "--yes"]).code, 0);
    let malformed = JsonValue::Object(checkpoint_format::JsonObject::from([
        ("name", JsonValue::from("side")),
        ("checkpoint_id", JsonValue::from("A".repeat(64))),
        ("promoted", JsonValue::Bool(false)),
    ]));
    world.append_journal(&malformed_command(checkpoint_format::JsonObject::from([(
        "side", malformed,
    )])));
    let before = world.mutable_bytes();
    let refused = world.run(&["undo", "--json"]);
    assert_eq!(refused.code, 1);
    assert_eq!(
        refused.stderr,
        format!(
            "REFUSED [record/bad-id] not a checkpoint id: {}\n",
            "A".repeat(64)
        )
    );
    let envelope = checkpoint_format::parse_json(&refused.stdout).unwrap();
    assert_eq!(
        envelope.as_object().unwrap().get("details"),
        Some(&JsonValue::Object(checkpoint_format::JsonObject::from([(
            "id",
            JsonValue::from("A".repeat(64))
        )])))
    );
    assert_eq!(world.mutable_bytes(), before);
}

#[test]
fn undo_text_and_journal_row_are_exactly_projected() {
    let world = World::new("undo-text");
    assert_eq!(world.run(&["fork", "main", "side", "--yes"]).code, 0);
    let output = world.run(&["undo"]);
    assert_eq!(output.code, 0, "{}", output.stderr);
    assert!(output
        .stdout
        .starts_with("undone: fork of main into \"side\" ("));
    assert!(output.stdout.contains(" ago)\nreceipt: {\"applied\":"));
    let last = world.journal_rows().pop().unwrap();
    let row = last.as_object().unwrap();
    assert_eq!(row.get("kind"), Some(&JsonValue::from("undo")));
    assert_eq!(row.get("command"), Some(&JsonValue::from("fork")));
    assert_eq!(
        row.get("summary"),
        Some(&JsonValue::from("undo: fork of main into \"side\""))
    );
    assert!(row.get("inverse").is_none());
    assert!(row.get("forward").is_none());
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn undo_compiled_rust_and_frozen_node_match_one_fork_journey() {
    let rust = TempDir::new("undo-diff-rust");
    let node = TempDir::new("undo-diff-node");
    let rust_cwd = rust.0.join("box");
    std::fs::create_dir_all(rust_cwd.join("work")).unwrap();
    std::fs::write(rust_cwd.join("work/one.txt"), b"one\n").unwrap();
    assert_eq!(
        run_js(&rust_cwd, &["init", "--project", "travel-diff"]).code,
        0
    );
    assert_eq!(
        run_js(
            &rust_cwd,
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
    assert_eq!(
        run_js(&rust_cwd, &["fork", "main", "side", "--yes"]).code,
        0
    );
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .or_else(|_| std::fs::read_to_string("/etc/hostname"))
        .expect("local hostname");
    std::fs::write(
        rust_cwd.join(".checkpoints/lock.json"),
        format!(
            "{{\"command\":\"dead-holder\",\"host\":\"{}\",\"pid\":99999999,\"started_at\":\"2026-08-27T00:00:00.000Z\"}}",
            host.trim()
        ),
    )
    .unwrap();
    let node_cwd = node.0.join("box");
    copy_tree(&rust_cwd, &node_cwd);

    let rust_out = run(&rust_cwd, &["undo", "--json"]);
    let node_out = run_js(&node_cwd, &["undo", "--json"]);
    assert_eq!(rust_out.code, 0, "{}", rust_out.stderr);
    assert_eq!(node_out.code, 0, "{}", node_out.stderr);
    let rust_payload = checkpoint_format::parse_json(rust_out.stdout.trim()).unwrap();
    let node_payload = checkpoint_format::parse_json(node_out.stdout.trim()).unwrap();
    let normalize = |value: &JsonValue| {
        let object = value.as_object().unwrap();
        checkpoint_format::JsonObject::from([
            (
                "reversed_summary",
                JsonValue::from(
                    object
                        .get("reversed")
                        .and_then(JsonValue::as_str)
                        .and_then(|value| value.rsplit_once(" (").map(|pair| pair.0))
                        .unwrap(),
                ),
            ),
            ("target_seq", object.get("target_seq").unwrap().clone()),
            ("command", object.get("command").unwrap().clone()),
            ("receipt", object.get("receipt").unwrap().clone()),
            ("notices", object.get("notices").unwrap().clone()),
        ])
    };
    assert_eq!(normalize(&rust_payload), normalize(&node_payload));

    let durable_fact = |cwd: &std::path::Path| {
        let current = std::fs::read(cwd.join(".checkpoints/current-head.json")).unwrap();
        let journal = std::fs::read_to_string(cwd.join(".checkpoints/journal.jsonl")).unwrap();
        let last = checkpoint_format::parse_json(journal.lines().last().unwrap()).unwrap();
        let row = last.as_object().unwrap();
        (
            current,
            checkpoint_format::JsonObject::from([
                ("kind", row.get("kind").unwrap().clone()),
                ("target_seq", row.get("target_seq").unwrap().clone()),
                ("command", row.get("command").unwrap().clone()),
                ("summary", row.get("summary").unwrap().clone()),
                ("receipt", row.get("receipt").unwrap().clone()),
            ]),
        )
    };
    assert_eq!(durable_fact(&rust_cwd), durable_fact(&node_cwd));
    assert_eq!(
        super::support::tree_bytes(&rust_cwd.join(".checkpoints/heads")),
        super::support::tree_bytes(&node_cwd.join(".checkpoints/heads"))
    );
    assert!(!rust_cwd.join(".checkpoints/heads/side.json").exists());
    assert!(!node_cwd.join(".checkpoints/heads/side.json").exists());

    let rust_records = (
        super::support::tree_bytes(&rust_cwd.join(".checkpoints/records")),
        super::support::tree_bytes(&rust_cwd.join(".checkpoints/objects")),
    );
    let node_world_bytes = {
        let records = super::support::tree_bytes(&node_cwd.join(".checkpoints/records"));
        let objects = super::support::tree_bytes(&node_cwd.join(".checkpoints/objects"));
        (records, objects)
    };
    assert_eq!(rust_records.0, node_world_bytes.0);
    assert_eq!(rust_records.1, node_world_bytes.1);
}
