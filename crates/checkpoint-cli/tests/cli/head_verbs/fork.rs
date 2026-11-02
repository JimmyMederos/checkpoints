use checkpoint_format::JsonValue;

use super::super::support::copy_dir;
use super::support::{fork_journal_fact, run, run_js, TempDir, World};

#[test]
fn fork_refusal_precedes_mutation_and_dry_run_is_not_a_flag_of_fork() {
    let world = World::new("fork-refusal");
    let unconfirmed = run(&world.cwd, &["fork", "main", "side"]);
    assert_eq!(unconfirmed.code, 1);
    assert!(unconfirmed
        .stderr
        .starts_with("REFUSED [ceremony/confirmation-required] Forking main:"));
    assert!(world.head("side").is_none(), "refusal created a head");

    // --dry-run used to be accepted and ignored (so `--dry-run --yes` forked
    // for real). It is refused now, with or without --yes, and nothing runs.
    for args in [
        vec!["fork", "main", "side", "--dry-run"],
        vec!["fork", "main", "side", "--dry-run", "--yes"],
    ] {
        let refused = run(&world.cwd, &args);
        assert_eq!(refused.code, 2, "{args:?}: {}", refused.stderr);
        assert!(refused.stderr.starts_with("REFUSED [cli/unknown-flag]"));
        assert!(world.head("side").is_none(), "{args:?} created a head");
    }

    let real = run(&world.cwd, &["fork", "main", "side", "--yes"]);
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
            "forked main -> head playing at {} (now the current head)\n",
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
    // Without --json a person still reads the consequence and how to confirm.
    let human = run(&world.cwd, &["fork", "main", "side"]);
    assert_eq!(human.code, 1);
    assert!(human.stderr.contains("Forking main"), "{}", human.stderr);
    assert!(human.stderr.contains("--yes"), "{}", human.stderr);
    assert!(human.stdout.contains("destructive: no"), "{}", human.stdout);
    assert!(!human.stderr.contains("!!"), "no loud notices expected");
    let refusal = run(&world.cwd, &["fork", "main", "side", "--json"]);
    assert_eq!(refusal.code, 1);
    // The measured detail rides in the envelope (stdout), not as a stderr blob.
    for exact in [
        "\"verb\": \"fork\"",
        "\"consequence\": {",
        "\"head\": \"side\"",
        "\"destructive\": false",
        "\"capture_notices\": []",
        "\"confirm_with\": \"confirm: true (CLI: --yes)\"",
    ] {
        assert!(
            refusal.stdout.contains(exact),
            "missing {exact}:\n{}",
            refusal.stdout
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
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn fork_real_binary_matches_frozen_javascript_for_the_same_journey() {
    let source = TempDir::new("fork-differential-source");
    let source_cwd = source.0.join("box");
    let source_root = source_cwd.join("work");
    std::fs::create_dir_all(&source_root).unwrap();
    std::fs::write(source_root.join("one.txt"), b"one\n").unwrap();
    let init = run_js(&source_cwd, &["init", "--project", "head-verbs"]);
    assert_eq!(init.code, 0, "{}", init.stderr);
    let save = run_js(
        &source_cwd,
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
