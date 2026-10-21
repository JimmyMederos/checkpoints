use std::path::Path;

use checkpoint_format::JsonValue;

use super::super::support::copy_dir;
use super::support::{run, run_crash, run_js, TempDir, World};

#[test]
fn delete_usage_guards_force_and_json_are_exact() {
    let world = World::new("delete-cli");
    let usage = run(&world.cwd, &["delete"]);
    assert_eq!(usage.code, 2);
    assert!(usage
        .stderr
        .starts_with("REFUSED [cli/usage] usage: ckpt delete <head> [--force]"));
    let empty = run(&world.cwd, &["delete", ""]);
    assert_eq!(empty.code, 2);
    assert!(empty
        .stderr
        .starts_with("REFUSED [cli/usage] usage: ckpt delete <head> [--force]"));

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
fn delete_has_no_dry_run_so_asking_for_one_deletes_nothing_and_missing_head_refuses() {
    let world = World::new("delete-dry-cli");
    assert_eq!(run(&world.cwd, &["fork", "main", "side", "--yes"]).code, 0);
    // `delete` used to take --dry-run, ignore it and delete for real. It now
    // refuses the flag it does not read (exit 2) and touches nothing.
    let refused = run(&world.cwd, &["delete", "side", "--dry-run"]);
    assert_eq!(refused.code, 2, "{}", refused.stderr);
    assert!(refused.stderr.starts_with("REFUSED [cli/unknown-flag]"));
    assert!(
        world.head("side").is_some(),
        "a refused flag deleted the head"
    );
    let deleted = run(&world.cwd, &["delete", "side"]);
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
    // The detail is no longer printed as a blob; --json carries it.
    let last_json = run(&world.cwd, &["delete", "last", "--json"]);
    assert_eq!(last_json.code, 1);
    assert!(
        last_json.stdout.contains("\"name\": \"last\""),
        "{}",
        last_json.stdout
    );
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn delete_null_current_refuses_before_mutation_like_javascript() {
    let source = TempDir::new("delete-null-source");
    let cwd = source.0.join("box");
    let root = cwd.join("work");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("one.txt"), b"one\n").unwrap();
    assert_eq!(run_js(&cwd, &["init", "--project", "head-verbs"]).code, 0);
    assert_eq!(
        run_js(
            &cwd,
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
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn delete_scalar_current_matches_javascript_undefined_semantics() {
    let source = TempDir::new("delete-scalar-source");
    let cwd = source.0.join("box");
    let root = cwd.join("work");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("one.txt"), b"one\n").unwrap();
    assert_eq!(run_js(&cwd, &["init", "--project", "head-verbs"]).code, 0);
    assert_eq!(
        run_js(
            &cwd,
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
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn delete_real_binary_matches_frozen_javascript_journey() {
    let source = TempDir::new("delete-differential-source");
    let cwd = source.0.join("box");
    let root = cwd.join("work");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("one.txt"), b"one\n").unwrap();
    assert_eq!(run_js(&cwd, &["init", "--project", "head-verbs"]).code, 0);
    assert_eq!(
        run_js(
            &cwd,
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
