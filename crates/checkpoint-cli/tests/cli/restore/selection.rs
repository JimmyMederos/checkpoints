use super::support::{
    clone_world, head_id, run, run_node, tree_bytes, world, world_mixed, KEY_B64,
};

fn assert_twin(args: &[&str], key: Option<&str>, tag: &str) {
    let rust_world = world(&format!("{tag}-rust"));
    let node_world = clone_world(&rust_world, &format!("{tag}-node"));
    let before = tree_bytes(&rust_world.store);
    let rust = run(&rust_world, args, key);
    let node = run_node(&node_world, args, key);
    assert_eq!(
        rust.code, node.code,
        "Rust={} Node={}",
        rust.stderr, node.stderr
    );
    assert_eq!(rust.stdout, node.stdout);
    assert_eq!(rust.stderr, node.stderr);
    assert_eq!(tree_bytes(&rust_world.store), before);
    assert_eq!(tree_bytes(&node_world.store), before);
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn restore_default_head_full_id_and_prefix_each_match_node() {
    let base = world("refs-base");
    let id = head_id(&base);
    let forms = [None, Some("main"), Some(id.as_str()), Some(&id[..12])];
    for (index, reference) in forms.into_iter().enumerate() {
        let rust_world = clone_world(&base, &format!("refs-rust-{index}"));
        let node_world = clone_world(&base, &format!("refs-node-{index}"));
        let mut args = vec!["restore"];
        if let Some(reference) = reference {
            args.push(reference);
        }
        args.extend(["--dry-run", "--json"]);
        let rust = run(&rust_world, &args, None);
        let node = run_node(&node_world, &args, None);
        assert_eq!(rust.code, 0, "{}", rust.stderr);
        assert_eq!(rust.stdout, node.stdout);
        assert_eq!(rust.stderr, node.stderr);
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn restore_argv_ignored_flags_separator_and_scope_lane_whitespace_match_node() {
    assert_twin(
        &[
            "restore",
            "main",
            "ignored-positional",
            "--yes",
            "--root",
            "ignored-root",
            "--dry-run",
            "--json",
            "--",
            "ignored-path",
        ],
        None,
        "ignored",
    );
    assert_twin(
        &["restore", "main", "--lanes", " env", "--json"],
        None,
        "lane-space",
    );
    assert_twin(
        &[
            "restore",
            "main",
            "--scopes",
            " shell, process ,unknown",
            "--json",
        ],
        Some(KEY_B64),
        "scope-trim",
    );
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn restore_missing_ref_and_wrong_key_refusals_match_node_and_write_nothing() {
    assert_twin(&["restore", "missing", "--json"], None, "missing-ref");
    assert_twin(&["restore", "--json"], None, "no-key-twin");
    assert_twin(
        &["restore", "--json"],
        Some("CAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAg="),
        "wrong-key-twin",
    );
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn restore_mixed_and_files_only_selection_defer_files_exactly_like_node() {
    let rust_world = world_mixed("mixed-rust");
    let node_world = clone_world(&rust_world, "mixed-node");
    for args in [
        vec!["restore", "--dry-run", "--json"],
        vec!["restore", "--lanes", "files", "--json"],
        vec!["restore", "--lanes", "files"],
    ] {
        let rust = run(&rust_world, &args, None);
        let node = run_node(&node_world, &args, None);
        assert_eq!(
            rust.code, node.code,
            "Rust={} Node={}",
            rust.stderr, node.stderr
        );
        assert_eq!(rust.stdout, node.stdout);
        assert_eq!(rust.stderr, node.stderr);
    }
    assert_eq!(tree_bytes(&rust_world.store), tree_bytes(&node_world.store));
}
