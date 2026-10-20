use std::fs;

use super::support::{node, rust, tree_bytes, TempDir};

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn missing_root_and_missing_flag_value_refuse_without_writes() {
    let temp = TempDir::new("errors");
    let before = tree_bytes(&temp.0);
    let missing = temp.0.join("absent");
    let mine = rust(
        &temp.0,
        &["size-report", "--root", missing.to_str().unwrap(), "--json"],
    );
    assert_eq!(mine.code, 1);
    assert!(!mine.stderr.is_empty());
    assert_eq!(tree_bytes(&temp.0), before);

    let mine = rust(&temp.0, &["size-report", "--limit"]);
    let frozen = node(&temp.0, &["size-report", "--limit"]);
    assert_eq!(mine.code, 1);
    assert_eq!(mine.code, frozen.code);
    assert_eq!(mine.stderr, frozen.stderr);
    assert_eq!(tree_bytes(&temp.0), before);
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn malformed_store_and_invalid_utf8_ignore_are_live_evidence_only() {
    let temp = TempDir::new("malformed");
    fs::create_dir(temp.0.join(".checkpoints")).unwrap();
    fs::write(temp.0.join(".checkpoints/store.json"), b"not json").unwrap();
    fs::write(temp.0.join(".secodeignore"), [0xff, b'\n']).unwrap();
    fs::write(temp.0.join("kept"), b"x").unwrap();
    let before = tree_bytes(&temp.0);
    let args = ["size-report", "--json"];
    let mine = rust(&temp.0, &args);
    let frozen = node(&temp.0, &args);
    assert_eq!(mine.code, 0, "{}", mine.stderr);
    assert_eq!(mine.stdout, frozen.stdout);
    assert_eq!(tree_bytes(&temp.0), before);
}
