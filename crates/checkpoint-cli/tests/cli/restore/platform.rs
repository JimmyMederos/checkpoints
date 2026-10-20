use super::support::{clone_world, run, run_node, tree_bytes, world_provider};

fn assert_read_only_twin(provider: &str, scope: &str, tag: &str) {
    let rust_world = world_provider(&format!("{tag}-rust"), provider, scope);
    let node_world = clone_world(&rust_world, &format!("{tag}-node"));
    let before = tree_bytes(&rust_world.store);
    let args = ["restore", "--json"];
    let rust = run(&rust_world, &args, None);
    let node = run_node(&node_world, &args, None);
    assert_eq!(rust.code, 0, "{}", rust.stderr);
    assert_eq!(rust.code, node.code, "Node={}", node.stderr);
    assert_eq!(rust.stdout, node.stdout);
    assert_eq!(rust.stderr, node.stderr);
    assert!(rust.stdout.contains("\"reported\""));
    assert!(rust
        .stdout
        .contains("provider declares itself read-only on this machine"));
    assert_eq!(tree_bytes(&rust_world.store), before);
    assert_eq!(tree_bytes(&node_world.store), before);

    let rust_text = run(&rust_world, &["restore"], None);
    let node_text = run_node(&node_world, &["restore"], None);
    assert_eq!(rust_text.code, node_text.code);
    assert_eq!(rust_text.stdout, node_text.stdout);
    assert_eq!(rust_text.stderr, node_text.stderr);
    assert!(rust_text.stdout.contains("REPORT-ONLY"));
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn restore_shell_and_windows_user_adapters_match_frozen_node_on_every_platform() {
    assert_read_only_twin("shell", "shell", "shell");
    assert_read_only_twin("windows-user", "user", "windows-user");
}
