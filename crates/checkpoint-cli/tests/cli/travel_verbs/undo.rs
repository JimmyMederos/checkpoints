use checkpoint_format::JsonValue;

use super::support::{run, run_js, TempDir, World};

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
    assert!(refused
        .stderr
        .contains("REFUSED [undo/escalate-to-journal]"));
    assert!(
        world.head("one").is_some(),
        "refusal mutated the older head"
    );

    let escalated = world.run(&["undo", "--escalate", "--json"]);
    assert_eq!(escalated.code, 0, "{}", escalated.stderr);
    assert!(world.head("one").is_none());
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
fn undo_overwrite_restores_displaced_head_and_removes_rescue() {
    let world = World::new("undo-overwrite");
    assert_eq!(world.run(&["fork", "main", "side", "--yes"]).code, 0);
    std::fs::write(world.cwd.join("work/one.txt"), b"two\n").unwrap();
    assert_eq!(world.run(&["save", "--files", "--root", "./work"]).code, 0);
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
        "REFUSED [record/bad-id] not a checkpoint id: \n{\n  \"id\": []\n}\n"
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
            "REFUSED [record/bad-id] not a checkpoint id: {}\n{{\n  \"id\": \"{}\"\n}}\n",
            "A".repeat(64),
            "A".repeat(64)
        )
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
fn undo_compiled_rust_and_frozen_node_match_one_fork_journey() {
    let rust = TempDir::new("undo-diff-rust");
    let node = TempDir::new("undo-diff-node");
    for root in [&rust.0, &node.0] {
        std::fs::create_dir_all(root.join("work")).unwrap();
        std::fs::write(root.join("work/one.txt"), b"one\n").unwrap();
    }
    fn journey(
        runner: fn(&std::path::Path, &[&str]) -> super::support::Outcome,
        cwd: &std::path::Path,
    ) {
        assert_eq!(runner(cwd, &["init", "--project", "travel-diff"]).code, 0);
        assert_eq!(
            runner(cwd, &["save", "--files", "--root", "./work"]).code,
            0
        );
        assert_eq!(runner(cwd, &["fork", "main", "side", "--yes"]).code, 0);
        let undone = runner(cwd, &["undo", "--json"]);
        assert_eq!(undone.code, 0, "{}", undone.stderr);
        let payload = checkpoint_format::parse_json(undone.stdout.trim()).unwrap();
        let row = payload.as_object().unwrap();
        assert_eq!(row.get("command"), Some(&JsonValue::from("fork")));
        assert_eq!(row.get("target_seq"), Some(&JsonValue::Int(2)));
        assert_eq!(row.get("notices"), Some(&JsonValue::Array(Vec::new())));
    }
    journey(run, &rust.0);
    journey(run_js, &node.0);
    assert!(!rust.0.join(".checkpoints/heads/side.json").exists());
    assert!(!node.0.join(".checkpoints/heads/side.json").exists());
}
