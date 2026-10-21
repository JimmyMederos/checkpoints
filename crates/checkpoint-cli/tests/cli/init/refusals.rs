use super::support::{
    assert_typed_refusal, config, init_args, node, node_with_key_env, normalized_snapshot,
    raw_snapshot, rust, rust_with_key_env, Runner, World,
};

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn help_and_value_refusals_precede_store_creation() {
    let cases: &[(&[&str], &str)] = &[
        (
            &["init", "--store"],
            "REFUSED [cli/flag-missing-value] --store needs a value\n{\n  \"flag\": \"store\",\n  \"got\": null,\n  \"hint\": \"write --store <value> or --store=<value>\"\n}\n",
        ),
        (
            &["init", "--project="],
            "REFUSED [cli/flag-missing-value] --project needs a value\n{\n  \"flag\": \"project\",\n  \"got\": \"\",\n  \"hint\": \"write --project <value> or --project=<value>\"\n}\n",
        ),
        (
            &["init", "--key-file", "--json"],
            "REFUSED [cli/flag-missing-value] --key-file needs a value — got the flag \"--json\"\n{\n  \"flag\": \"key-file\",\n  \"got\": \"--json\",\n  \"hint\": \"write --key-file <value> or --key-file=<value>\"\n}\n",
        ),
    ];
    for (index, (tail, expected)) in cases.iter().enumerate() {
        for runner in [rust as Runner, node as Runner] {
            let world = World::new(&format!("parser-{index}"));
            let out = runner(&world, tail);
            assert_eq!(out.code, 1);
            assert!(out.stdout_bytes.is_empty());
            assert_eq!(out.stderr_bytes, expected.as_bytes());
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
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn missing_key_file_is_governed_zero_write_in_rust() {
    let rust_world = World::new("rust-key-missing");
    let missing = rust_world.root.join("missing.key");
    let tail = [
        "init",
        "--project",
        "key",
        "--key-file",
        missing.to_str().unwrap(),
    ];
    let args = init_args(&rust_world, &tail);
    let out = rust(&rust_world, &args);
    assert_eq!(out.code, 1);
    assert!(!rust_world.store.exists());

    let node_world = World::new("node-key-missing");
    let missing = node_world.root.join("missing.key");
    let tail = [
        "init",
        "--project",
        "key",
        "--key-file",
        missing.to_str().unwrap(),
    ];
    let args = init_args(&node_world, &tail);
    let frozen = node(&node_world, &args);
    assert_eq!(frozen.code, 1);
    assert!(!raw_snapshot(&node_world.store).is_empty());

    let rust_world = World::new("rust-key-unreadable");
    let directory = rust_world.root.join("key-directory");
    std::fs::create_dir_all(&directory).unwrap();
    let tail = [
        "init",
        "--project",
        "key",
        "--key-file",
        directory.to_str().unwrap(),
    ];
    let out = rust(&rust_world, &init_args(&rust_world, &tail));
    assert_eq!(out.code, 1);
    assert!(!rust_world.store.exists());
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn key_preflight_wins_before_malformed_store_only_in_governed_rust_order() {
    let rust_world = World::new("rust-key-vs-config");
    std::fs::create_dir_all(&rust_world.store).unwrap();
    std::fs::write(rust_world.store.join("store.json"), b"{").unwrap();
    let before = raw_snapshot(&rust_world.store);
    let missing = rust_world.root.join("missing.key");
    let tail = [
        "init",
        "--project",
        "p",
        "--key-file",
        missing.to_str().unwrap(),
    ];
    let rust_out = rust(&rust_world, &init_args(&rust_world, &tail));
    assert_eq!(rust_out.code, 1);
    assert!(!rust_out.stderr.contains("store/config-unreadable"));
    assert_eq!(raw_snapshot(&rust_world.store), before);

    let node_world = World::new("node-key-vs-config");
    std::fs::create_dir_all(&node_world.store).unwrap();
    std::fs::write(node_world.store.join("store.json"), b"{").unwrap();
    let missing = node_world.root.join("missing.key");
    let tail = [
        "init",
        "--project",
        "p",
        "--key-file",
        missing.to_str().unwrap(),
    ];
    let node_out = node(&node_world, &init_args(&node_world, &tail));
    assert_eq!(node_out.code, 1);
    assert!(node_out
        .stderr
        .starts_with("REFUSED [store/config-unreadable]"));
    assert!(node_world.store.join("objects").is_dir());
    assert!(node_world.store.join("records").is_dir());
    assert!(node_world.store.join("heads").is_dir());
    assert!(node_world.store.join("tmp").is_dir());
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn malformed_config_refuses_without_rewriting_evidence() {
    for runner in [rust as Runner, node as Runner] {
        let world = World::new("malformed");
        std::fs::create_dir_all(&world.store).unwrap();
        std::fs::write(world.store.join("store.json"), b"{\"schema_version\":").unwrap();
        let before = std::fs::read(world.store.join("store.json")).unwrap();
        let args = init_args(&world, &["init", "--project", "p"]);
        let out = runner(&world, &args);
        let detail_start = out.stderr.find("\n{").unwrap();
        let detail = checkpoint_format::parse_json(&out.stderr[detail_start + 1..])
            .unwrap()
            .into_object()
            .unwrap();
        let cause = detail
            .get("cause")
            .and_then(checkpoint_format::JsonValue::as_str)
            .unwrap();
        assert_typed_refusal(
            &out,
            "store/config-unreadable",
            &format!(
                "store config at {} is not valid JSON (truncated or corrupt): {cause}",
                world.store.join("store.json").display()
            ),
            &checkpoint_format::JsonObject::from([
                (
                    "root",
                    checkpoint_format::JsonValue::from(world.store.display().to_string()),
                ),
                ("cause", checkpoint_format::JsonValue::from(cause)),
            ]),
        );
        assert_eq!(
            std::fs::read(world.store.join("store.json")).unwrap(),
            before
        );
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn valid_file_and_environment_key_classes_match_frozen_node() {
    for (tag, bytes) in [
        ("raw", vec![7_u8; 32]),
        ("passphrase", b"  correct horse battery staple\n".to_vec()),
    ] {
        let rust_world = World::new(&format!("rust-key-{tag}"));
        let node_world = World::new(&format!("node-key-{tag}"));
        let rust_key = rust_world.root.join("key");
        let node_key = node_world.root.join("key");
        std::fs::write(&rust_key, &bytes).unwrap();
        std::fs::write(&node_key, &bytes).unwrap();
        let rust_tail = [
            "init",
            "--project",
            "keys",
            "--key-file",
            rust_key.to_str().unwrap(),
        ];
        let node_tail = [
            "init",
            "--project",
            "keys",
            "--key-file",
            node_key.to_str().unwrap(),
        ];
        assert_eq!(
            rust(&rust_world, &init_args(&rust_world, &rust_tail)).code,
            0
        );
        assert_eq!(
            node(&node_world, &init_args(&node_world, &node_tail)).code,
            0
        );
        assert_eq!(
            normalized_snapshot(&rust_world.store),
            normalized_snapshot(&node_world.store)
        );
    }

    for value in [
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        "environment passphrase",
    ] {
        let rust_world = World::new("rust-key-env");
        let node_world = World::new("node-key-env");
        let rust_args = init_args(&rust_world, &["init", "--project", "keys"]);
        let node_args = init_args(&node_world, &["init", "--project", "keys"]);
        assert_eq!(rust_with_key_env(&rust_world, &rust_args, value).code, 0);
        assert_eq!(node_with_key_env(&node_world, &node_args, value).code, 0);
        assert_eq!(
            normalized_snapshot(&rust_world.store),
            normalized_snapshot(&node_world.store)
        );
    }

    for runner in [rust_with_key_env, node_with_key_env] {
        let world = World::new("empty-key-env");
        let args = init_args(&world, &["init", "--project", "keys"]);
        assert_eq!(runner(&world, &args, "").code, 0);
    }

    for runner in [rust_with_key_env, node_with_key_env] {
        let world = World::new("key-file-precedence");
        let init = init_args(&world, &["init", "--project", "keys"]);
        assert_eq!(node(&world, &init).code, 0);
        let mut object = config(&world.store);
        let mut settings = object
            .get("settings")
            .cloned()
            .unwrap()
            .into_object()
            .unwrap();
        let mut kdf = settings
            .get("env_key_kdf")
            .cloned()
            .unwrap()
            .into_object()
            .unwrap();
        kdf.set("N", checkpoint_format::JsonValue::Int(3));
        settings.set("env_key_kdf", checkpoint_format::JsonValue::Object(kdf));
        object.set("settings", checkpoint_format::JsonValue::Object(settings));
        let stamped = checkpoint_format::config::stamp_config(&object).unwrap();
        std::fs::write(
            world.store.join("store.json"),
            checkpoint_format::canonicalize(&checkpoint_format::JsonValue::Object(stamped))
                .unwrap(),
        )
        .unwrap();
        let key = world.root.join("raw.key");
        std::fs::write(&key, [9_u8; 32]).unwrap();
        let tail = [
            "init",
            "--project",
            "keys",
            "--key-file",
            key.to_str().unwrap(),
        ];
        let args = init_args(&world, &tail);
        assert_eq!(runner(&world, &args, "must-not-be-derived").code, 0);
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn missing_kdf_repairs_empty_before_passphrase_and_refuses_history_first() {
    for history in [false, true] {
        for runner in [rust as Runner, node as Runner] {
            let world = World::new(if history { "kdf-history" } else { "kdf-empty" });
            let args = init_args(&world, &["init", "--project", "kdf"]);
            assert_eq!(node(&world, &args).code, 0);
            let mut object = config(&world.store);
            let mut settings = object
                .get("settings")
                .cloned()
                .unwrap()
                .into_object()
                .unwrap();
            settings.remove("env_key_kdf");
            object.set("settings", checkpoint_format::JsonValue::Object(settings));
            let stamped = checkpoint_format::config::stamp_config(&object).unwrap();
            std::fs::write(
                world.store.join("store.json"),
                checkpoint_format::canonicalize(&checkpoint_format::JsonValue::Object(stamped))
                    .unwrap(),
            )
            .unwrap();
            if history {
                let id = "a".repeat(64);
                let path = world
                    .store
                    .join("records")
                    .join("aa")
                    .join(format!("{id}.json"));
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, b"{}" as &[u8]).unwrap();
            }
            let key = world.root.join("passphrase.key");
            std::fs::write(&key, b"passphrase").unwrap();
            let tail = [
                "init",
                "--project",
                "kdf",
                "--key-file",
                key.to_str().unwrap(),
            ];
            let before = raw_snapshot(&world.store);
            let out = runner(&world, &init_args(&world, &tail));
            if history {
                let root = world.store.display().to_string();
                assert_typed_refusal(
                    &out,
                    "store/kdf-salt-missing",
                    &format!(
                        "store config at {} has lost settings.env_key_kdf; minting a new salt would make every passphrase-sealed value permanently unopenable",
                        world.store.join("store.json").display()
                    ),
                    &checkpoint_format::JsonObject::from([
                        ("root", checkpoint_format::JsonValue::from(root.as_str())),
                        (
                            "recover",
                            checkpoint_format::JsonValue::from(
                                "restore the original store.json (the salt is not secret, but it is not regenerable)",
                            ),
                        ),
                    ]),
                );
                assert_eq!(raw_snapshot(&world.store), before);
            } else {
                assert_eq!(out.code, 0, "{}", out.stderr);
                assert!(config(&world.store)
                    .get("settings")
                    .and_then(checkpoint_format::JsonValue::as_object)
                    .and_then(|settings| settings.get("env_key_kdf"))
                    .is_some());
            }
        }
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn missing_integrity_repairs_empty_and_refuses_history() {
    for history in [false, true] {
        for runner in [rust as Runner, node as Runner] {
            let world = World::new(if history {
                "integrity-history"
            } else {
                "integrity-empty"
            });
            let args = init_args(&world, &["init", "--project", "integrity"]);
            assert_eq!(node(&world, &args).code, 0);
            let mut object = config(&world.store);
            object.remove("integrity");
            std::fs::write(
                world.store.join("store.json"),
                checkpoint_format::canonicalize(&checkpoint_format::JsonValue::Object(object))
                    .unwrap(),
            )
            .unwrap();
            if history {
                let id = "b".repeat(64);
                let path = world
                    .store
                    .join("records")
                    .join("bb")
                    .join(format!("{id}.json"));
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, b"{}" as &[u8]).unwrap();
            }
            let before = raw_snapshot(&world.store);
            let out = runner(&world, &args);
            if history {
                let root = world.store.display().to_string();
                assert_typed_refusal(
                    &out,
                    "store/config-unstamped",
                    &format!(
                        "store config at {} carries no integrity hash but the store has history; refusing rather than stamping whatever it now says",
                        world.store.join("store.json").display()
                    ),
                    &checkpoint_format::JsonObject::from([
                        ("root", checkpoint_format::JsonValue::from(root.as_str())),
                        (
                            "recover",
                            checkpoint_format::JsonValue::from(
                                "restore the original store.json, or stamp it deliberately with a tool that knows what it is vouching for",
                            ),
                        ),
                    ]),
                );
                assert_eq!(raw_snapshot(&world.store), before);
            } else {
                assert_eq!(out.code, 0, "{}", out.stderr);
                assert!(config(&world.store)
                    .get("integrity")
                    .and_then(checkpoint_format::JsonValue::as_str)
                    .is_some());
            }
        }
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn foreign_tampered_and_future_schema_refusals_preserve_config_bytes() {
    for case in ["foreign", "tampered", "schema"] {
        for runner in [rust as Runner, node as Runner] {
            let world = World::new(&format!("refusal-{case}"));
            let init = init_args(&world, &["init", "--project", "owner"]);
            assert_eq!(node(&world, &init).code, 0);
            if case != "foreign" {
                let mut object = config(&world.store);
                if case == "tampered" {
                    object.set("project_id", checkpoint_format::JsonValue::from("edited"));
                } else {
                    object.set("schema_version", checkpoint_format::JsonValue::from("2.0"));
                    object = checkpoint_format::config::stamp_config(&object).unwrap();
                }
                std::fs::write(
                    world.store.join("store.json"),
                    checkpoint_format::canonicalize(&checkpoint_format::JsonValue::Object(object))
                        .unwrap(),
                )
                .unwrap();
            }
            let before = raw_snapshot(&world.store);
            let project = if case == "foreign" { "other" } else { "owner" };
            let tail = ["init", "--project", project];
            let args = init_args(&world, &tail);
            let out = runner(&world, &args);
            let code = match case {
                "foreign" => "store/foreign-store",
                "tampered" => "store/config-tampered",
                _ => "store/unknown-schema-major",
            };
            let root = world.store.display().to_string();
            let store_file = world.store.join("store.json").display().to_string();
            let (message, detail) = match case {
                "foreign" => (
                    format!("store at {root} belongs to owner/owner, not other/other"),
                    checkpoint_format::JsonObject::from([
                        ("root", checkpoint_format::JsonValue::from(root.as_str())),
                        (
                            "found",
                            checkpoint_format::JsonValue::Object(
                                checkpoint_format::JsonObject::from([
                                    ("project_id", checkpoint_format::JsonValue::from("owner")),
                                    ("root_id", checkpoint_format::JsonValue::from("owner")),
                                ]),
                            ),
                        ),
                        (
                            "wanted",
                            checkpoint_format::JsonValue::Object(
                                checkpoint_format::JsonObject::from([
                                    ("project_id", checkpoint_format::JsonValue::from("other")),
                                    ("root_id", checkpoint_format::JsonValue::from("other")),
                                ]),
                            ),
                        ),
                    ]),
                ),
                "tampered" => {
                    let object = config(&world.store);
                    let claimed = object
                        .get("integrity")
                        .and_then(checkpoint_format::JsonValue::as_str)
                        .unwrap();
                    let actual =
                        checkpoint_format::hash_canonical(&checkpoint_format::JsonValue::Object(
                            checkpoint_format::omit(&object, &["integrity"]),
                        ))
                        .unwrap();
                    (
                        format!("store config at {store_file} does not match its integrity hash"),
                        checkpoint_format::JsonObject::from([
                            ("root", checkpoint_format::JsonValue::from(root.as_str())),
                            ("claimed", checkpoint_format::JsonValue::from(claimed)),
                            ("actual", checkpoint_format::JsonValue::from(actual)),
                        ]),
                    )
                }
                _ => (
                    format!("store at {root} is schema 2.0; this version of ckpt speaks 1.0"),
                    checkpoint_format::JsonObject::from([
                        ("root", checkpoint_format::JsonValue::from(root.as_str())),
                        ("found", checkpoint_format::JsonValue::from("2.0")),
                        ("speaks", checkpoint_format::JsonValue::from("1.0")),
                    ]),
                ),
            };
            assert_typed_refusal(&out, code, &message, &detail);
            assert_eq!(raw_snapshot(&world.store), before);
        }
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn foreign_store_refuses_before_passphrase_derivation() {
    let world = World::new("foreign-before-key");
    let init = init_args(&world, &["init", "--project", "owner"]);
    assert_eq!(node(&world, &init).code, 0);
    let mut object = config(&world.store);
    let mut settings = object
        .get("settings")
        .cloned()
        .unwrap()
        .into_object()
        .unwrap();
    let mut kdf = settings
        .get("env_key_kdf")
        .cloned()
        .unwrap()
        .into_object()
        .unwrap();
    kdf.set("N", checkpoint_format::JsonValue::Int(3));
    settings.set("env_key_kdf", checkpoint_format::JsonValue::Object(kdf));
    object.set("settings", checkpoint_format::JsonValue::Object(settings));
    let stamped = checkpoint_format::config::stamp_config(&object).unwrap();
    std::fs::write(
        world.store.join("store.json"),
        checkpoint_format::canonicalize(&checkpoint_format::JsonValue::Object(stamped)).unwrap(),
    )
    .unwrap();
    let key = world.root.join("passphrase.key");
    std::fs::write(&key, b"must not derive").unwrap();
    let tail = [
        "init",
        "--project",
        "other",
        "--key-file",
        key.to_str().unwrap(),
    ];
    let out = rust(&world, &init_args(&world, &tail));
    assert_eq!(out.code, 1);
    assert!(out.stderr.starts_with("REFUSED [store/foreign-store]"));
}
