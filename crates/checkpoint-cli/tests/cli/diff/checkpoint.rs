use super::support::{node, rust, tree_bytes, World, C1, C2};
#[cfg(unix)]
use super::support::{node_from_deleted_cwd, rust_from_deleted_cwd};

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn checkpoint_json_and_text_are_byte_exact_node_twins_and_zero_write() {
    let world = World::new("checkpoint-twin");
    let before = tree_bytes(&world.root);
    for extra in [["--json"].as_slice(), [].as_slice()] {
        let mut args = vec!["diff", C1, C2, "--detail", "hunks"];
        args.extend_from_slice(extra);
        let mine = rust(&world, &args);
        let frozen = node(&world, &args);
        assert_eq!(
            (mine.code, &mine.stdout, &mine.stderr),
            (frozen.code, &frozen.stdout, &frozen.stderr)
        );
        assert_eq!(mine.code, 0);
    }
    assert_eq!(tree_bytes(&world.root), before);
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn equal_checkpoint_inputs_are_an_exact_empty_node_twin() {
    let world = World::new("checkpoint-equal");
    for json in [false, true] {
        let mut args = vec!["diff", C1, C1];
        if json {
            args.push("--json");
        }
        let mine = rust(&world, &args);
        let frozen = node(&world, &args);
        assert_eq!(
            (mine.code, &mine.stdout, &mine.stderr),
            (frozen.code, &frozen.stdout, &frozen.stderr)
        );
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn missing_manifest_blob_is_typed_and_changes_no_durable_bytes() {
    let world = World::new("missing-manifest");
    let manifest = world
        .store
        .join("objects/a9/a9c7e98ac1fe1676c0e4c32dad97cf71f551b32695758f9682d408060b95ae2b");
    std::fs::remove_file(manifest).unwrap();
    let before = tree_bytes(&world.root);
    let out = rust(&world, &["diff", C1, C2, "--json"]);
    assert_eq!(out.code, 1);
    assert!(out.stdout.is_empty());
    assert!(
        out.stderr.starts_with("REFUSED [cas/missing-object]"),
        "{}",
        out.stderr
    );
    assert_eq!(tree_bytes(&world.root), before);
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn since_fork_json_and_human_are_exact_node_twins() {
    let world = World::new("fork-twin");
    for json in [false, true] {
        let mut args = vec!["diff", "side", "main", "--since-fork"];
        if json {
            args.push("--json");
        }
        let mine = rust(&world, &args);
        let frozen = node(&world, &args);
        assert_eq!(
            (mine.code, &mine.stdout, &mine.stderr),
            (frozen.code, &frozen.stdout, &frozen.stderr)
        );
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn selectors_separator_unmatched_notice_and_extra_positionals_match() {
    let world = World::new("selectors");
    let args = [
        "diff", C1, C2, "ignored", "--json", "--", "src\\", "missing", "--detail",
    ];
    let mine = rust(&world, &args);
    let frozen = node(&world, &args);
    assert_eq!(
        (mine.code, &mine.stdout, &mine.stderr),
        (frozen.code, &frozen.stdout, &frozen.stderr)
    );
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn selector_dedupe_subtree_and_case_sensitive_miss_match_node() {
    let world = World::new("selector-shapes");
    let args = [
        "diff",
        C1,
        C2,
        "--json",
        "--",
        "change.txt",
        "change.txt/",
        "CHANGE.TXT",
    ];
    let mine = rust(&world, &args);
    let frozen = node(&world, &args);
    assert_eq!(
        (mine.code, &mine.stdout, &mine.stderr),
        (frozen.code, &frozen.stdout, &frozen.stderr)
    );
    assert_eq!(mine.stdout.matches("\"change.txt\"").count(), 2);
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn absent_current_defaults_and_malformed_record_refusal_are_zero_write() {
    for tag in ["missing-current", "bad-record"] {
        let world = World::new(tag);
        let args = if tag == "missing-current" {
            std::fs::remove_file(world.store.join("current-head.json")).unwrap();
            vec!["diff", "--json"]
        } else {
            std::fs::write(
                world.store.join(format!("records/0a/{C1}.json")),
                b"{broken\n",
            )
            .unwrap();
            vec!["diff", C1, C2, "--json"]
        };
        let before = tree_bytes(&world.root);
        let mine = rust(&world, &args);
        let frozen = node(&world, &args);
        if tag == "missing-current" {
            assert_eq!(
                (mine.code, &mine.stdout, &mine.stderr),
                (frozen.code, &frozen.stdout, &frozen.stderr)
            );
            assert_eq!(mine.code, 0);
        } else {
            assert_eq!(mine.code, 1);
            assert_eq!(frozen.code, 1);
            assert!(mine.stdout.is_empty());
            assert!(frozen.stdout.is_empty());
            assert_eq!(
                mine.stderr,
                "REFUSED [json/malformed] invalid JSON: expected a string key in object at byte 1\n{\n  \"offset\": 1,\n  \"cause\": \"expected a string key in object\"\n}\n"
            );
            assert!(frozen.stderr.contains("SyntaxError"));
        }
        assert_eq!(tree_bytes(&world.root), before);
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn missing_value_and_missing_ref_are_exact_refusals() {
    let world = World::new("refusals");
    for args in [
        vec!["diff", C1, C2, "--budget"],
        vec!["diff", "missing", C2, "--json"],
    ] {
        let mine = rust(&world, &args);
        let frozen = node(&world, &args);
        assert_eq!(
            (mine.code, &mine.stdout, &mine.stderr),
            (frozen.code, &frozen.stdout, &frozen.stderr)
        );
        assert_eq!(mine.code, 1);
    }
}

#[cfg(unix)]
#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn deleted_cwd_root_resolution_precedes_bad_detail_in_both_binaries() {
    let rust_world = World::new("deleted-cwd-rust");
    let rust_before = tree_bytes(&rust_world.root);
    let mine = rust_from_deleted_cwd(&rust_world, &["diff", C1, C2, "--detail", "invalid"]);
    assert_eq!(mine.code, 1);
    assert!(!mine.stderr.contains("diff/bad-detail"), "{}", mine.stderr);
    assert_eq!(tree_bytes(&rust_world.root), rust_before);

    let node_world = World::new("deleted-cwd-node");
    let node_before = tree_bytes(&node_world.root);
    let frozen = node_from_deleted_cwd(&node_world, &["diff", C1, C2, "--detail", "invalid"]);
    assert_eq!(frozen.code, 1);
    assert!(
        !frozen.stderr.contains("diff/bad-detail"),
        "{}",
        frozen.stderr
    );
    assert_eq!(tree_bytes(&node_world.root), node_before);
}
