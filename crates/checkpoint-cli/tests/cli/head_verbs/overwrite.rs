use std::path::Path;

use checkpoint_format::JsonValue;

use super::super::support::copy_dir;
use super::support::{durable_head_fact, run, run_crash, run_js, TempDir, World};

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
    let saved = run(
        &world.cwd,
        &[
            "save",
            "--files",
            "--root",
            "./work",
            "--store",
            ".checkpoints",
        ],
    );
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
        .contains("main's 2 checkpoints stay reachable via fork \"pre-main-"));
    assert!(refused.stderr.contains("--yes"), "{}", refused.stderr);
    assert!(
        refused.stdout.contains("destructive: yes"),
        "{}",
        refused.stdout
    );
    assert!(!refused.stderr.contains("!!"), "no loud notices expected");
    let refused_json = run(&world.cwd, &["overwrite", "main", "side", "--json"]);
    assert_eq!(refused_json.code, 1);
    assert!(refused_json.stdout.contains("\"capture_notices\": []"));
    assert!(refused_json
        .stdout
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
    assert!(
        rescue_name.starts_with("pre-main-"),
        "named for the head it preserves"
    );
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

/// The safety head is named for the head it preserves. `ckpt overwrite side
/// main` keeps SIDE's old tip; it was minted `pre-main-*` (named for the
/// incoming line), so `heads --all` showed a `pre-main` head holding side's
/// work, and the ceremony called side "the current line" while main was the
/// one checked out. A raw-id target and a save on a rewound head already
/// named it for the overwritten head.
#[test]
fn the_safety_head_is_named_for_the_head_it_preserves() {
    let (world, first, second) = prepare_overwrite_world("overwrite-names-the-loser");
    let refused = run(&world.cwd, &["overwrite", "side", "main"]);
    assert_eq!(refused.code, 1);
    assert!(
        refused
            .stderr
            .contains("side's 1 checkpoint stays reachable via fork \"pre-side-"),
        "{}",
        refused.stderr
    );
    assert!(
        !refused.stderr.contains("current line"),
        "side is not the current line: {}",
        refused.stderr
    );

    let result = world.json(&["overwrite", "side", "main", "--yes", "--json"]);
    let rescue = result
        .as_object()
        .and_then(|o| o.get("rescue_head"))
        .and_then(JsonValue::as_object)
        .unwrap();
    let name = rescue.get("name").and_then(JsonValue::as_str).unwrap();
    assert!(name.starts_with("pre-side-"), "{name}");
    assert_eq!(
        rescue.get("checkpoint_id"),
        Some(&JsonValue::from(first.as_str())),
        "the safety head holds side's old tip"
    );
    assert_eq!(rescue.get("forked_from"), Some(&JsonValue::from("side")));
    assert_eq!(
        world
            .head("side")
            .and_then(|head| head.as_object()?.get("checkpoint_id").cloned()),
        Some(JsonValue::from(second.as_str()))
    );
}

#[test]
fn overwrite_usage_missing_and_unknown_dry_run_are_exact() {
    let world = World::new("overwrite-usage-cli");
    for args in [vec!["overwrite"], vec!["overwrite", "main"]] {
        let out = run(&world.cwd, &args);
        assert_eq!(out.code, 2);
        assert!(out
            .stderr
            .starts_with("REFUSED [cli/usage] usage: ckpt overwrite <head> <checkpoint-or-head>"));
    }
    let empty = run(&world.cwd, &["overwrite", "main", ""]);
    assert_eq!(empty.code, 2);
    assert!(empty
        .stderr
        .starts_with("REFUSED [cli/usage] usage: ckpt overwrite <head> <checkpoint-or-head>"));
    let missing = run(&world.cwd, &["overwrite", "absent", "main", "--yes"]);
    assert_eq!(missing.code, 1);
    assert!(missing.stderr.starts_with("REFUSED [head/missing]"));

    assert_eq!(run(&world.cwd, &["fork", "main", "side", "--yes"]).code, 0);
    // --dry-run is not a flag of overwrite: it used to be ignored, so
    // `--dry-run --yes` moved the head. It is refused, and the head stays.
    let before = std::fs::read(world.cwd.join(".checkpoints/heads/main.json")).unwrap();
    let refused = run(
        &world.cwd,
        &["overwrite", "main", "side", "--dry-run", "--yes"],
    );
    assert_eq!(refused.code, 2, "{}", refused.stderr);
    assert!(refused.stderr.starts_with("REFUSED [cli/unknown-flag]"));
    assert_eq!(
        std::fs::read(world.cwd.join(".checkpoints/heads/main.json")).unwrap(),
        before
    );
    let real = run(&world.cwd, &["overwrite", "main", "side", "--yes"]);
    assert_eq!(real.code, 0, "{}", real.stderr);
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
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
        #[cfg(not(windows))]
        assert!(
            outcome.stderr.contains("ENOENT")
                || outcome.stderr.contains("not found")
                || outcome.stderr.contains("No such file"),
            "{}",
            outcome.stderr
        );
        // Windows spells ERROR_PATH_NOT_FOUND (3) its own way; exact, not a
        // loosening of the Linux assertion above.
        #[cfg(windows)]
        assert!(
            outcome.stderr.contains(
                "code: 3, kind: NotFound, message: \"The system cannot find the path specified.\""
            ),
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
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn overwrite_real_binary_matches_frozen_javascript_journey() {
    let source = TempDir::new("overwrite-differential-source");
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
    // A DELIBERATE divergence: the JS engine named the safety head for the
    // incoming head (`pre-side-*`); this one names it for the head it
    // preserves (`pre-main-*`, see the_safety_head_is_named_for_the_head_it_preserves).
    // Same stamp, same fact, different name.
    let rescue_named = |root: &Path, prefix: &str| {
        std::fs::read_dir(root.join(".checkpoints/heads"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .find(|name| name.starts_with(prefix) && name.ends_with(".json"))
            .unwrap()
            .trim_end_matches(".json")
            .to_string()
    };
    let rust_rescue = rescue_named(&rust, "pre-main-");
    let js_rescue = rescue_named(&js, "pre-side-");
    assert_eq!(
        rust_rescue.trim_start_matches("pre-main-"),
        js_rescue.trim_start_matches("pre-side-")
    );
    assert_eq!(head_fact(&rust, &rust_rescue), head_fact(&js, &js_rescue));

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
