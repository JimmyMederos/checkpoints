use std::fs;

use super::support::{node, rust, tree_bytes, TempDir};

fn ordinary(root: &std::path::Path) {
    fs::create_dir(root.join("large")).unwrap();
    fs::create_dir(root.join("small")).unwrap();
    fs::create_dir(root.join(".checkpoints")).unwrap();
    fs::write(root.join("root.txt"), b"abc").unwrap();
    fs::write(root.join("large/a"), vec![0_u8; 2048]).unwrap();
    fs::write(root.join("small/b"), vec![0_u8; 10]).unwrap();
    fs::write(root.join(".checkpoints/store.json"), b"malformed store").unwrap();
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn size_report_compiled_rust_and_frozen_node_match_complete_json_and_zero_write() {
    let temp = TempDir::new("json-twin");
    ordinary(&temp.0);
    let before = tree_bytes(&temp.0);
    let args = [
        "size-report",
        "ignored-positional",
        "--json",
        "--key-file",
        "/definitely/missing",
        "--",
        "ignored-rest",
    ];
    let mine = rust(&temp.0, &args);
    let frozen = node(&temp.0, &args);
    assert_eq!(mine.code, 0, "{}", mine.stderr);
    assert_eq!(mine.code, frozen.code);
    assert_eq!(mine.stderr, frozen.stderr);
    assert_eq!(mine.stdout, frozen.stdout);
    assert_eq!(tree_bytes(&temp.0), before);
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn size_report_text_is_byte_exact_against_frozen_node() {
    let temp = TempDir::new("text-twin");
    ordinary(&temp.0);
    let mine = rust(&temp.0, &["size-report"]);
    let frozen = node(&temp.0, &["size-report"]);
    assert_eq!(mine.code, 0, "{}", mine.stderr);
    assert_eq!(mine.stdout, frozen.stdout);
    assert_eq!(mine.stderr, "");
    assert!(mine.stdout.ends_with('\n'));
    assert!(mine.stdout.contains("NOT applied, nothing was written"));
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn empty_and_limit_boundary_outputs_match_frozen_node() {
    let temp = TempDir::new("empty-limit");
    let empty_args = ["size-report", "--json"];
    let empty_mine = rust(&temp.0, &empty_args);
    let empty_frozen = node(&temp.0, &empty_args);
    assert_eq!(empty_mine.stdout, empty_frozen.stdout);

    fs::create_dir(temp.0.join("first")).unwrap();
    fs::create_dir(temp.0.join("second")).unwrap();
    fs::write(temp.0.join("first/a"), b"aa").unwrap();
    fs::write(temp.0.join("second/b"), b"b").unwrap();
    for limit in [
        "NaN",
        "2.9",
        "-1",
        "-Infinity",
        "Infinity",
        "1e400",
        "0x10",
        "0x20000000000001",
        "\u{feff}2\u{feff}",
        "\u{0085}2\u{0085}",
        "\u{001c}2\u{001c}",
    ] {
        let args = ["size-report", "--json", "--limit", limit];
        let mine = rust(&temp.0, &args);
        let frozen = node(&temp.0, &args);
        assert_eq!(
            (mine.code, &mine.stdout, &mine.stderr),
            (frozen.code, &frozen.stdout, &frozen.stderr),
            "limit={limit}"
        );
    }
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn quarter_unit_human_rounding_matches_frozen_to_fixed() {
    let temp = TempDir::new("to-fixed");
    fs::write(temp.0.join("file"), vec![0_u8; 1280]).unwrap();
    let mine = rust(&temp.0, &["size-report"]);
    let frozen = node(&temp.0, &["size-report"]);
    assert_eq!(mine.stdout, frozen.stdout);
    assert!(mine.stdout.contains("1.3 KiB"));
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn sparse_large_number_json_matches_frozen_node() {
    let temp = TempDir::new("large-number");
    fs::File::create(temp.0.join("a"))
        .unwrap()
        .set_len(9_007_199_254_740_991)
        .unwrap();
    fs::File::create(temp.0.join("b"))
        .unwrap()
        .set_len(2)
        .unwrap();
    let args = ["size-report", "--json"];
    let mine = rust(&temp.0, &args);
    let frozen = node(&temp.0, &args);
    assert_eq!(mine.code, 0, "{}", mine.stderr);
    assert_eq!(mine.stdout, frozen.stdout);
    assert!(mine.stdout.contains("9007199254740992"));
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn explicit_relative_root_and_store_boundary_match_frozen_node() {
    let temp = TempDir::new("explicit-boundary");
    fs::create_dir(temp.0.join("project")).unwrap();
    fs::create_dir(temp.0.join("project/private-store")).unwrap();
    fs::write(temp.0.join("project/kept"), b"abc").unwrap();
    fs::write(temp.0.join("project/private-store/object"), vec![0_u8; 100]).unwrap();
    let args = [
        "size-report",
        "--root",
        "project",
        "--store",
        "project/private-store",
        "--json",
        "--yes",
        "--dry-run",
        "--unknown",
    ];
    let mine = rust(&temp.0, &args);
    let frozen = node(&temp.0, &args);
    assert_eq!(mine.code, 0, "{}", mine.stderr);
    assert_eq!(mine.stdout, frozen.stdout);
    assert!(mine.stdout.contains("\"total_bytes\": 3"));
}
