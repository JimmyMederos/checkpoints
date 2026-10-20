#[cfg(unix)]
use checkpoint_format::JsonValue;

use super::support::{initialize, run, run_paused, tree_bytes, TempDir};
#[cfg(unix)]
use super::support::{json, normalized, run_js};

#[cfg(unix)]
#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn load_existing_link_plan_and_announcement_match_frozen_node() {
    use std::os::unix::fs::symlink;

    let rust = TempDir::new("load-link-rust");
    let node = TempDir::new("load-link-node");
    for (cwd, js) in [(&rust.0, false), (&node.0, true)] {
        let invoke = if js { run_js } else { run };
        std::fs::create_dir_all(cwd.join("work")).unwrap();
        std::fs::write(cwd.join("work/target-a"), b"a").unwrap();
        symlink("target-a", cwd.join("work/link")).unwrap();
        assert_eq!(invoke(cwd, &["init", "--project", "wave3"]).code, 0);
        assert_eq!(
            invoke(cwd, &["save", "--files", "--root", "./work"]).code,
            0
        );
        std::fs::remove_file(cwd.join("work/link")).unwrap();
        symlink("target-b", cwd.join("work/link")).unwrap();
    }
    let args = ["load", "main", "--root", "./work", "--yes", "--json"];
    let rust_out = run(&rust.0, &args);
    let node_out = run_js(&node.0, &args);
    assert_eq!(rust_out.code, 0, "{}", rust_out.stderr);
    assert_eq!(node_out.code, 0, "{}", node_out.stderr);
    let rust_json = json(&rust_out);
    let node_json = json(&node_out);
    assert_eq!(normalized(&rust_json), normalized(&node_json));
    let plan = rust_json
        .as_object()
        .and_then(|value| value.get("files"))
        .and_then(JsonValue::as_object)
        .and_then(|value| value.get("plan"))
        .and_then(JsonValue::as_object)
        .unwrap();
    for key in ["create", "update", "chmod"] {
        assert!(!plan
            .get(key)
            .and_then(JsonValue::as_array)
            .unwrap()
            .iter()
            .any(|value| value.as_str() == Some("link")));
    }
    assert_eq!(
        std::fs::read_link(rust.0.join("work/link")).unwrap(),
        std::path::Path::new("target-a")
    );
}

#[test]
fn load_swapped_root_after_planning_refuses_without_store_or_tree_effects() {
    let temp = TempDir::new("load-root-swap");
    initialize(&temp.0, false);
    std::fs::write(temp.0.join("work/one.txt"), b"changed\n").unwrap();
    let before_store = tree_bytes(&temp.0.join(".checkpoints"));
    let original = temp.0.join("original");
    let replacement = temp.0.join("work");
    let out = run_paused(
        &temp.0,
        "load:planned-before-confirm",
        &["load", "main", "--root", "./work", "--yes"],
        || {
            std::fs::rename(&replacement, &original).unwrap();
            std::fs::create_dir(&replacement).unwrap();
            std::fs::write(replacement.join("replacement"), b"replacement\n").unwrap();
        },
    );
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("restore/root-identity-changed"));
    assert_eq!(
        std::fs::read(original.join("one.txt")).unwrap(),
        b"changed\n"
    );
    assert_eq!(
        std::fs::read(replacement.join("replacement")).unwrap(),
        b"replacement\n"
    );
    assert!(!temp
        .0
        .join(".checkpoints/restore/restore-intent.json")
        .exists());
    assert_eq!(tree_bytes(&temp.0.join(".checkpoints")), before_store);
}

#[test]
fn load_source_tip_moved_after_planning_refuses_without_load_effects() {
    let temp = TempDir::new("load-source-race");
    initialize(&temp.0, false);
    std::fs::write(temp.0.join("work/one.txt"), b"planned-live\n").unwrap();
    let mut after_intervening_store = Vec::new();
    let mut after_intervening_tree = Vec::new();
    let out = run_paused(
        &temp.0,
        "load:planned-before-confirm",
        &["load", "main", "--root", "./work", "--yes"],
        || {
            let save = run(&temp.0, &["save", "--files", "--root", "./work"]);
            assert_eq!(save.code, 0, "{}", save.stderr);
            after_intervening_store = tree_bytes(&temp.0.join(".checkpoints"));
            after_intervening_tree = tree_bytes(&temp.0.join("work"));
        },
    );
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("restore/source-tip-moved"));
    assert_eq!(
        tree_bytes(&temp.0.join(".checkpoints")),
        after_intervening_store
    );
    assert_eq!(tree_bytes(&temp.0.join("work")), after_intervening_tree);
}
