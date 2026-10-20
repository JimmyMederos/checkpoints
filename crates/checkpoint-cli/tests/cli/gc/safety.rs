use super::output::{normalize, normalize_text, stable_bytes};
use super::support::{node, rust, tree_bytes, World};

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn report_dry_run_and_unconsented_variants_change_no_store_bytes() {
    for args in [
        vec!["gc"],
        vec!["gc", "--dry-run"],
        vec!["gc", "ignored", "--unknown", "--", "path"],
    ] {
        let world = World::new("report-zero-write");
        world.add_old_garbage();
        let before = tree_bytes(&world.store);
        let outcome = rust(&world, &args);
        assert_eq!(outcome.code, 0, "{}", outcome.stderr);
        assert_eq!(tree_bytes(&world.store), before);
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn yes_and_truthy_inline_yes_sweep_while_dry_run_plus_yes_still_sweeps() {
    for args in [
        vec!["gc", "--yes"],
        vec!["gc", "--yes=false"],
        vec!["gc", "--dry-run", "--yes"],
    ] {
        let world = World::new("consent-coercion");
        world.add_old_garbage();
        let outcome = rust(&world, &args);
        assert_eq!(outcome.code, 0, "{}", outcome.stderr);
        assert!(world.store.join("gc").is_dir());
        assert!(outcome.stdout.contains("The sweep RAN."));
    }
}

#[test]
#[ignore = "intentionally diverges from the retired JS engine: GC output carries rescue_heads and receipt retention"]
fn truthy_boolean_and_dry_run_plus_yes_match_frozen_node_consequences() {
    for args in [
        vec!["gc", "--yes=false", "--json"],
        vec!["gc", "--dry-run", "--yes", "--json"],
    ] {
        let rust_world = World::new("coercion-rust");
        let node_world = World::new("coercion-node");
        rust_world.add_old_garbage();
        node_world.add_old_garbage();
        let rust_out = rust(&rust_world, &args);
        let node_out = node(&node_world, &args);
        assert_eq!(rust_out.code, node_out.code);
        assert_eq!(rust_out.stderr, node_out.stderr);
        assert_eq!(
            normalize(checkpoint_format::parse_plain_json(&rust_out.stdout).unwrap()),
            normalize(checkpoint_format::parse_plain_json(&node_out.stdout).unwrap())
        );
        assert_eq!(stable_bytes(&rust_world), stable_bytes(&node_world));
    }

    let rust_world = World::new("ignored-rust");
    let node_world = World::new("ignored-node");
    rust_world.add_old_garbage();
    node_world.add_old_garbage();
    let args = ["gc", "extra", "--unknown", "--", "ignored"];
    let rust_out = rust(&rust_world, &args);
    let node_out = node(&node_world, &args);
    assert_eq!(rust_out.code, node_out.code);
    assert_eq!(rust_out.stderr, node_out.stderr);
    assert_eq!(
        normalize_text(&rust_out.stdout),
        normalize_text(&node_out.stdout)
    );
    assert_eq!(stable_bytes(&rust_world), stable_bytes(&node_world));
    assert!(!rust_world.store.join("gc").exists());
    assert!(!node_world.store.join("gc").exists());
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn empty_inline_booleans_and_duplicate_last_value_match_node_without_overconsent() {
    for (args, swept) in [
        (vec!["gc", "--yes="], false),
        (vec!["gc", "--yes", "--yes="], false),
        (vec!["gc", "--yes=", "--yes"], true),
        (vec!["gc", "--json="], false),
        (vec!["gc", "--json", "--json="], false),
    ] {
        let rust_world = World::new("empty-inline-rust");
        let node_world = World::new("empty-inline-node");
        rust_world.add_old_garbage();
        node_world.add_old_garbage();
        let rust_out = rust(&rust_world, &args);
        let node_out = node(&node_world, &args);
        assert_eq!(rust_out.code, node_out.code);
        assert_eq!(rust_out.stderr, node_out.stderr);
        assert_eq!(
            normalize_text(&rust_out.stdout),
            normalize_text(&node_out.stdout)
        );
        assert_eq!(rust_world.store.join("gc").exists(), swept);
        assert_eq!(node_world.store.join("gc").exists(), swept);
        assert_eq!(stable_bytes(&rust_world), stable_bytes(&node_world));
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn held_lock_and_malformed_reachability_refuse_before_gc_receipts() {
    let world = World::new("refusals");
    world.add_old_garbage();
    let mut lock = checkpoint_store::StoreLock::new(&world.store).unwrap();
    lock.acquire("holder").unwrap();
    let held = rust(&world, &["gc", "--yes"]);
    assert_eq!(held.code, 1);
    assert!(held.stderr.starts_with("REFUSED [lock/held] "));
    assert!(!world.store.join("gc").exists());
    lock.release().unwrap();

    let head = std::fs::read_dir(world.store.join("heads"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::write(head, b"{\"checkpoint_id\":null}\n").unwrap();
    let malformed = rust(&world, &["gc", "--yes"]);
    assert_eq!(malformed.code, 1);
    assert!(malformed.stderr.starts_with("REFUSED [gc/cannot-assess] "));
    assert!(!world.store.join("gc").exists());
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn malformed_and_pruned_reachable_records_refuse_in_both_binaries_without_gc_writes() {
    for malformed in [false, true] {
        let rust_world = World::new(if malformed {
            "malformed-rust"
        } else {
            "pruned-rust"
        });
        let node_world = World::new(if malformed {
            "malformed-node"
        } else {
            "pruned-node"
        });
        for world in [&rust_world, &node_world] {
            let record = world.current_record_path();
            if malformed {
                std::fs::write(record, b"{bad\n").unwrap();
            } else {
                std::fs::remove_file(record).unwrap();
            }
        }
        let rust_before = stable_bytes(&rust_world);
        let node_before = stable_bytes(&node_world);
        let rust_out = rust(&rust_world, &["gc", "--yes"]);
        let node_out = node(&node_world, &["gc", "--yes"]);
        assert_eq!(rust_out.code, 1);
        assert_eq!(node_out.code, 1);
        assert!(rust_out.stderr.starts_with("REFUSED [gc/cannot-assess] "));
        assert!(node_out.stderr.starts_with("REFUSED [gc/cannot-assess] "));
        assert_eq!(stable_bytes(&rust_world), rust_before);
        assert_eq!(stable_bytes(&node_world), node_before);
        assert!(!rust_world.store.join("gc").exists());
        assert!(!node_world.store.join("gc").exists());
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn missing_value_parser_refusal_precedes_gc_open_and_matches_node() {
    let rust_world = World::new("parser-rust");
    let node_world = World::new("parser-node");
    let rust_out = rust(&rust_world, &["gc", "--key-file"]);
    let node_out = node(&node_world, &["gc", "--key-file"]);
    assert_eq!(rust_out.code, node_out.code);
    assert_eq!(rust_out.stdout, node_out.stdout);
    assert_eq!(rust_out.stderr, node_out.stderr);
    assert!(!rust_world.store.join("gc").exists());
    assert!(!node_world.store.join("gc").exists());
}
