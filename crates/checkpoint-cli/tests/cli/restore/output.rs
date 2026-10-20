use super::support::{clone_world, run, run_node, tree_bytes, world, KEY_B64};

#[test]
fn restore_dry_run_is_descriptor_only_and_byte_zero() {
    let world = world("dry");
    let before = tree_bytes(&world.store);
    let outcome = run(&world, &["restore", "--dry-run", "--json"], None);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(outcome.stdout.contains("\"would_apply\""));
    assert!(!outcome.stdout.contains("secret-value"));
    assert_eq!(tree_bytes(&world.store), before);
}

#[test]
fn restore_success_is_redacted_in_json_and_exact_in_text() {
    let world = world("success");
    let before = tree_bytes(&world.store);
    let json = run(&world, &["restore", "--json"], Some(KEY_B64));
    assert_eq!(json.code, 0, "{}", json.stderr);
    let payload = checkpoint_format::parse_json(&json.stdout).unwrap();
    let applied = payload
        .as_object()
        .unwrap()
        .get("applied")
        .and_then(checkpoint_format::JsonValue::as_array)
        .unwrap()[0]
        .as_object()
        .unwrap();
    assert_eq!(
        applied.get("names"),
        Some(&checkpoint_format::JsonValue::Array(vec![
            checkpoint_format::JsonValue::from("WAVE6_SECRET"),
        ]))
    );
    assert_eq!(
        applied.get("values_redacted"),
        Some(&checkpoint_format::JsonValue::Bool(true))
    );
    assert!(!json.stdout.contains("secret-value"));
    assert_eq!(tree_bytes(&world.store), before);

    let text = run(&world, &["restore"], Some(KEY_B64));
    assert_eq!(text.code, 0, "{}", text.stderr);
    assert!(text
        .stdout
        .contains("env capture capture-1 taken 2026-08-28T12:00:00.000Z\n"));
    assert!(text.stdout.contains("applied process/process: 1 entries (process-scope restore returns an env patch for the next child process; no parent shell is mutated)\n"));
    assert!(!text.stdout.contains("secret-value"));
}

#[test]
fn restore_wrong_key_refuses_without_store_motion() {
    let world = world("wrong-key");
    let before = tree_bytes(&world.store);
    let outcome = run(
        &world,
        &["restore", "--json"],
        Some("CAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAg="),
    );
    assert_eq!(outcome.code, 1);
    assert!(outcome
        .stderr
        .starts_with("REFUSED [env/unopenable-entries]"));
    assert!(!outcome.stderr.contains("secret-value"));
    assert_eq!(tree_bytes(&world.store), before);
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn restore_compiled_rust_and_frozen_node_match_complete_json_and_text() {
    let rust_world = world("twin-rust");
    let node_world = clone_world(&rust_world, "twin-node");
    let rust_json = run(&rust_world, &["restore", "--json"], Some(KEY_B64));
    let node_json = run_node(&node_world, &["restore", "--json"], Some(KEY_B64));
    assert_eq!(
        rust_json.code, node_json.code,
        "Rust={} Node={}",
        rust_json.stderr, node_json.stderr
    );
    let rust_payload = checkpoint_format::parse_json(&rust_json.stdout).unwrap();
    let node_payload = checkpoint_format::parse_json(&node_json.stdout).unwrap();
    assert_eq!(
        rust_payload, node_payload,
        "Rust={}\nNode={}",
        rust_json.stdout, node_json.stdout
    );
    assert_eq!(rust_json.stdout, node_json.stdout);

    let rust_text = run(&rust_world, &["restore"], Some(KEY_B64));
    let node_text = run_node(&node_world, &["restore"], Some(KEY_B64));
    assert_eq!(rust_text.code, node_text.code);
    assert_eq!(rust_text.stdout, node_text.stdout);
    assert_eq!(rust_text.stderr, node_text.stderr);
    assert_eq!(tree_bytes(&rust_world.store), tree_bytes(&node_world.store));
}
