use checkpoint_format::JsonValue;
use checkpoint_store::{HeadStore, MoveOptions, Publisher};

use super::support::{direct_save, direct_store, run, simple_payload, TempDir, World, FIXED_MS};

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
    assert_eq!(object.len(), 6);
    assert_eq!(object.get("files_changed"), Some(&JsonValue::Bool(false)));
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
fn undo_of_a_load_says_the_files_stay_and_its_command_brings_them_back() {
    let temp = TempDir::new("undo-load-files");
    // A quote and a space: the command goes through a shell.
    let project = temp.0.join("it's mine");
    std::fs::create_dir_all(project.join("sub")).unwrap();
    let write = |name: &str, text: &str| std::fs::write(project.join(name), text).unwrap();
    let ckpt = |cwd: &std::path::Path, args: &[&str]| {
        let out = run(cwd, args);
        assert_eq!(out.code, 0, "{args:?}: {}{}", out.stdout, out.stderr);
        out.stdout
    };
    write("a.txt", "one\n");
    ckpt(&project, &["init", "--project", "p"]);
    ckpt(&project, &["save"]);
    ckpt(&project, &["fork", "main", "old", "--yes"]);
    write("a.txt", "two\n");
    ckpt(&project, &["save"]);
    write("a.txt", "unsaved\n");
    write("sub/new.txt", "unsaved too\n");
    #[cfg(unix)]
    let sub = super::support::tree_bytes(&project.join("sub"));
    let load = ["load", "old", "--yes", "--confirm-unusual"];

    // Two rounds: the second load has its own rescue.
    for (round, cwd) in [project.clone(), project.join("sub")].iter().enumerate() {
        write("a.txt", &format!("unsaved {round}\n"));
        ckpt(&project, &load);
        std::fs::create_dir_all(cwd).unwrap();
        let said = ckpt(cwd, &["undo"]);
        assert!(said.contains("files were not changed"), "{said}");
        assert_eq!(std::fs::read(project.join("a.txt")).unwrap(), b"one\n");
        let command = said
            .split('`')
            .find(|part| part.starts_with("ckpt restore-files"))
            .unwrap_or_else(|| panic!("no command: {said}"));
        assert!(command.ends_with(" --yes"), "{command}");
        #[cfg(unix)]
        {
            let bin = std::path::Path::new(env!("CARGO_BIN_EXE_ckpt"))
                .parent()
                .unwrap();
            let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
            // From anywhere: it names the store and the directory.
            let out = std::process::Command::new("sh")
                .args(["-c", command])
                .current_dir(&temp.0)
                .env("PATH", path)
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(0), "{command}: {err}");
            let text = std::fs::read_to_string(project.join("a.txt")).unwrap();
            assert_eq!(text, format!("unsaved {round}\n"));
            assert_eq!(super::support::tree_bytes(&project.join("sub")), sub);
        }
        // The next save goes where it went before the load.
        let said = ckpt(&project, &["save", "--allow-unchanged"]);
        assert!(said.contains("onto head main"), "{said}");
    }

    ckpt(&project, &load);
    let doc = checkpoint_format::parse_json(ckpt(&project, &["undo", "--json"]).trim()).unwrap();
    let doc = doc.as_object().unwrap();
    assert_eq!(doc.get("files_changed"), Some(&JsonValue::Bool(false)));
    let told = doc.get("before_load").unwrap().as_object().unwrap();
    let command = told.get("command").unwrap().as_str().unwrap();
    let checkpoint = told.get("checkpoint").unwrap().as_str().unwrap();
    assert!(
        command.starts_with(&format!("ckpt restore-files {checkpoint} ")),
        "{command}"
    );

    // A load that had nothing to rescue names no older rescue.
    std::fs::remove_file(project.join("a.txt")).unwrap();
    let _ = std::fs::remove_dir_all(project.join("sub"));
    ckpt(&project, &["load", "old", "--yes"]);
    let said = ckpt(&project, &["undo"]);
    assert!(said.contains("no checkpoint of the files"), "{said}");
    assert!(run(&project, &["help", "undo"])
        .stdout
        .contains("FILES ARE NOT CHANGED"));
}
