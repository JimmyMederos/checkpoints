use super::support::{
    config, init_args, node, normalized_snapshot, raw_snapshot, rust, Runner, World,
};

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn fresh_layout_and_config_match_and_cross_open() {
    let rust_world = World::new("rust-cross");
    let node_world = World::new("node-cross");
    let rust_args = init_args(&rust_world, &["init", "--project", "cross", "--json"]);
    let node_args = init_args(&node_world, &["init", "--project", "cross", "--json"]);
    assert_eq!(rust(&rust_world, &rust_args).code, 0);
    assert_eq!(node(&node_world, &node_args).code, 0);
    assert_eq!(
        normalized_snapshot(&rust_world.store),
        normalized_snapshot(&node_world.store)
    );
    assert_eq!(
        normalized_snapshot(&rust_world.store)
            .iter()
            .map(|(path, kind, _)| (path.as_str(), kind.as_str()))
            .collect::<Vec<_>>(),
        [
            ("heads", "dir"),
            ("objects", "dir"),
            ("records", "dir"),
            ("store.json", "file"),
            ("tmp", "dir")
        ]
    );
    for world in [&rust_world, &node_world] {
        let stored = config(&world.store);
        assert_eq!(
            stored
                .get("project_id")
                .and_then(checkpoint_format::JsonValue::as_str),
            Some("cross")
        );
        assert_eq!(
            stored
                .get("root_id")
                .and_then(checkpoint_format::JsonValue::as_str),
            Some("cross")
        );
    }
    assert_eq!(node(&rust_world, &rust_args).code, 0);
    assert_eq!(rust(&node_world, &node_args).code, 0);
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn omitted_project_and_repeat_are_byte_stable() {
    for runner in [rust as Runner, node as Runner] {
        let world = World::new("default-project");
        let args = init_args(&world, &["init"]);
        assert_eq!(runner(&world, &args).code, 0);
        let before = raw_snapshot(&world.store);
        assert_eq!(runner(&world, &args).code, 0);
        assert_eq!(raw_snapshot(&world.store), before);
        let expected = world.root.file_name().unwrap().to_str().unwrap();
        assert_eq!(
            config(&world.store)
                .get("project_id")
                .and_then(checkpoint_format::JsonValue::as_str),
            Some(expected)
        );
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn legacy_rust_identity_reopens_without_rewrite_and_node_limitation_is_explicit() {
    let world = World::new("legacy");
    let legacy_root = checkpoint_capture::payload::root_identity(&world.store);
    checkpoint_store::init_store(&world.store, "legacy", &legacy_root, || 1_787_000_000_000)
        .unwrap();
    let before = raw_snapshot(&world.store);
    let args = init_args(&world, &["init", "--project", "legacy"]);
    assert_eq!(rust(&world, &args).code, 0);
    assert_eq!(raw_snapshot(&world.store), before);
    let frozen = node(&world, &args);
    assert_eq!(frozen.code, 1);
    assert!(frozen.stderr.starts_with("REFUSED [store/foreign-store]"));
    assert_eq!(raw_snapshot(&world.store), before);
}
