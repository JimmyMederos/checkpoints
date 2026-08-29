use super::support::{init_args, node, raw_snapshot, rust, Runner, World};

#[test]
fn help_and_value_refusals_precede_store_creation() {
    let cases: &[&[&str]] = &[
        &["init", "--store"],
        &["init", "--project="],
        &["init", "--key-file", "--json"],
    ];
    for (index, tail) in cases.iter().enumerate() {
        for runner in [rust as Runner, node as Runner] {
            let world = World::new(&format!("parser-{index}"));
            let out = runner(&world, tail);
            assert_eq!(out.code, 1);
            assert!(out.stderr.starts_with("REFUSED [cli/flag-missing-value]"));
            assert!(!world.store.exists());
        }
    }
    for runner in [rust as Runner, node as Runner] {
        let world = World::new("help");
        let out = runner(&world, &["init", "--help"]);
        assert_eq!(out.code, 0);
        assert!(out.stderr.is_empty());
        assert!(!world.store.exists());
    }
}

#[test]
fn missing_key_file_is_governed_zero_write_in_rust() {
    let rust_world = World::new("rust-key-missing");
    let missing = rust_world.root.join("missing.key");
    let args = init_args(
        &rust_world,
        &[
            "init",
            "--project",
            "key",
            "--key-file",
            missing.to_str().unwrap(),
        ],
    );
    let out = rust(&rust_world, &args);
    assert_eq!(out.code, 1);
    assert!(!rust_world.store.exists());

    let node_world = World::new("node-key-missing");
    let missing = node_world.root.join("missing.key");
    let args = init_args(
        &node_world,
        &[
            "init",
            "--project",
            "key",
            "--key-file",
            missing.to_str().unwrap(),
        ],
    );
    let frozen = node(&node_world, &args);
    assert_eq!(frozen.code, 1);
    assert!(!raw_snapshot(&node_world.store).is_empty());
}

#[test]
fn malformed_config_refuses_without_rewriting_evidence() {
    for runner in [rust as Runner, node as Runner] {
        let world = World::new("malformed");
        std::fs::create_dir_all(&world.store).unwrap();
        std::fs::write(world.store.join("store.json"), b"{\"schema_version\":").unwrap();
        let before = std::fs::read(world.store.join("store.json")).unwrap();
        let args = init_args(&world, &["init", "--project", "p"]);
        let out = runner(&world, &args);
        assert_eq!(out.code, 1);
        assert!(out.stderr.starts_with("REFUSED [store/config-unreadable]"));
        assert_eq!(
            std::fs::read(world.store.join("store.json")).unwrap(),
            before
        );
    }
}
