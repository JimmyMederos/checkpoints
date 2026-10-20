use super::support::{init_args, node, normalized_json, normalized_text, rust, Runner, World};

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn explicit_text_and_json_match_frozen_node() {
    for json in [false, true] {
        let rust_world = World::new(if json { "rust-json" } else { "rust-text" });
        let node_world = World::new(if json { "node-json" } else { "node-text" });
        let mut tail = vec!["init", "--project", "init-parity"];
        if json {
            tail.push("--json");
        }
        let rust_out = rust(&rust_world, &init_args(&rust_world, &tail));
        let node_out = node(&node_world, &init_args(&node_world, &tail));
        if json {
            assert_eq!(
                normalized_json(&rust_out, &rust_world.store),
                normalized_json(&node_out, &node_world.store)
            );
        } else {
            assert_eq!(
                normalized_text(&rust_out, &rust_world.store),
                normalized_text(&node_out, &node_world.store)
            );
        }
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn defaults_duplicates_inline_unknown_and_rest_match_frozen_node() {
    let cases: &[&[&str]] = &[
        &["init", "--json="],
        &["init", "--project=   "],
        &["init", "--project=--literal"],
        &[
            "--project=first",
            "init",
            "--project=second",
            "--json=false",
        ],
        &[
            "init",
            "--project=a=b",
            "--unknown",
            "extra",
            "--json",
            "--",
            "--ignored",
        ],
    ];
    for (index, tail) in cases.iter().enumerate() {
        let rust_world = World::new(&format!("rust-argv-{index}"));
        let node_world = World::new(&format!("node-argv-{index}"));
        let rust_out = rust(&rust_world, &init_args(&rust_world, tail));
        let node_out = node(&node_world, &init_args(&node_world, tail));
        if tail
            .iter()
            .any(|arg| *arg == "--json" || *arg == "--json=false")
        {
            assert_eq!(
                normalized_json(&rust_out, &rust_world.store),
                normalized_json(&node_out, &node_world.store)
            );
        } else {
            assert_eq!(
                normalized_text(&rust_out, &rust_world.store),
                normalized_text(&node_out, &node_world.store)
            );
        }
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn duplicate_store_and_json_use_the_frozen_last_value() {
    for runner in [rust as Runner, node as Runner] {
        let world = World::new("duplicate-flags");
        let ignored = world.root.join("ignored-store");
        let selected = world.root.join("selected-store");
        let args = [
            "--store",
            ignored.to_str().unwrap(),
            "init",
            "--store",
            selected.to_str().unwrap(),
            "--project",
            "duplicate",
            "--json",
            "--json=",
        ];
        let out = runner(&world, &args);
        assert_eq!(
            normalized_text(&out, &selected),
            "initialized checkpoint store at <STORE>\nproject: duplicate\n"
        );
        assert!(!ignored.exists());
        assert!(selected.join("store.json").is_file());
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn repeated_initialization_keeps_frozen_text() {
    for runner in [rust as Runner, node as Runner] {
        let world = World::new("repeat-text");
        let args = init_args(&world, &["init", "--project", "repeat"]);
        let first = runner(&world, &args);
        let second = runner(&world, &args);
        assert_eq!(
            normalized_text(&first, &world.store),
            normalized_text(&second, &world.store)
        );
    }
}
