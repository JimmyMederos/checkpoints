use super::support::{clone_world, env_manifest_path, run, run_node, tree_bytes, world, KEY_B64};

#[test]
#[ignore = "intentionally diverges from the retired JS engine: evidence_complete is false when the ENV manifest is unreadable"]
fn restore_dry_run_ignores_corrupt_manifest_but_real_run_refuses_without_motion() {
    let rust_world = world("corrupt-rust");
    let node_world = clone_world(&rust_world, "corrupt-node");
    std::fs::write(env_manifest_path(&rust_world), b"{broken").unwrap();
    std::fs::write(env_manifest_path(&node_world), b"{broken").unwrap();
    let before_rust = tree_bytes(&rust_world.store);
    let before_node = tree_bytes(&node_world.store);

    let rust_dry = run(&rust_world, &["restore", "--dry-run", "--json"], None);
    let node_dry = run_node(&node_world, &["restore", "--dry-run", "--json"], None);
    assert_eq!(rust_dry.code, 0, "{}", rust_dry.stderr);
    assert_eq!(rust_dry.stdout, node_dry.stdout);
    assert_eq!(rust_dry.stderr, node_dry.stderr);

    let rust_dry_text = run(&rust_world, &["restore", "--dry-run"], None);
    let node_dry_text = run_node(&node_world, &["restore", "--dry-run"], None);
    assert_eq!(rust_dry_text.code, node_dry_text.code);
    assert_eq!(rust_dry_text.stdout, node_dry_text.stdout);
    assert_eq!(rust_dry_text.stderr, node_dry_text.stderr);

    let rust_empty = run(&rust_world, &["restore", "--lanes", "files"], None);
    let node_empty = run_node(&node_world, &["restore", "--lanes", "files"], None);
    assert_eq!(rust_empty.code, node_empty.code);
    assert_eq!(rust_empty.stdout, node_empty.stdout);
    assert_eq!(rust_empty.stderr, node_empty.stderr);

    let rust_real = run(&rust_world, &["restore", "--json"], Some(KEY_B64));
    let node_real = run_node(&node_world, &["restore", "--json"], Some(KEY_B64));
    assert_eq!(rust_real.code, 1);
    assert_eq!(node_real.code, 1);
    assert!(
        rust_real.stderr.starts_with("REFUSED [cas/corrupt-object]"),
        "{}",
        rust_real.stderr
    );
    assert_eq!(tree_bytes(&rust_world.store), before_rust);
    assert_ne!(tree_bytes(&node_world.store), before_node);
    assert!(node_world.store.join("quarantine").is_dir());
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn restore_missing_manifest_is_typed_and_changes_no_other_store_bytes() {
    let world = world("missing-manifest-rust");
    let node = clone_world(&world, "missing-manifest-node");
    let manifest = env_manifest_path(&world);
    let node_manifest = env_manifest_path(&node);
    std::fs::remove_file(&manifest).unwrap();
    std::fs::remove_file(&node_manifest).unwrap();
    let before = tree_bytes(&world.store);
    let node_before = tree_bytes(&node.store);
    let outcome = run(&world, &["restore", "--json"], Some(KEY_B64));
    let node_outcome = run_node(&node, &["restore", "--json"], Some(KEY_B64));
    assert_eq!(outcome.code, node_outcome.code);
    assert_eq!(outcome.stdout, node_outcome.stdout);
    assert_eq!(outcome.stderr, node_outcome.stderr);
    assert!(
        outcome.stderr.contains("cas/missing-object"),
        "{}",
        outcome.stderr
    );
    assert_eq!(tree_bytes(&world.store), before);
    assert_eq!(tree_bytes(&node.store), node_before);
    assert!(!manifest.exists());
}
