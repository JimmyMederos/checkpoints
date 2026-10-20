use std::fs;

use super::support::{rust, TempDir};

#[cfg(unix)]
#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn links_count_as_zero_bytes_and_match_frozen_node() {
    use std::os::unix::fs::symlink;

    use super::support::node;

    let temp = TempDir::new("link");
    fs::write(temp.0.join("target"), b"abc").unwrap();
    symlink("target", temp.0.join("link")).unwrap();
    let args = ["size-report", "--json"];
    let mine = rust(&temp.0, &args);
    let frozen = node(&temp.0, &args);
    assert_eq!(mine.code, 0, "{}", mine.stderr);
    assert_eq!(mine.stdout, frozen.stdout);
    assert!(mine.stdout.contains("\"total_files\": 2"));
    assert!(mine.stdout.contains("\"total_bytes\": 3"));
}

#[test]
fn non_ascii_equal_byte_ties_use_the_documented_utf16_adaptation() {
    let temp = TempDir::new("unicode-order");
    for name in ["文", "ä", "Z"] {
        fs::create_dir(temp.0.join(name)).unwrap();
        fs::write(temp.0.join(name).join("f"), b"x").unwrap();
    }
    let mine = rust(&temp.0, &["size-report", "--json"]);
    assert_eq!(mine.code, 0, "{}", mine.stderr);
    let z = mine.stdout.find("\"path\": \"Z\"").unwrap();
    let a = mine.stdout.find("\"path\": \"ä\"").unwrap();
    let cjk = mine.stdout.find("\"path\": \"文\"").unwrap();
    assert!(z < a && a < cjk);
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn astral_category_text_padding_counts_utf16_code_units_like_javascript() {
    let temp = TempDir::new("astral-padding");
    fs::create_dir(temp.0.join("😀")).unwrap();
    fs::write(temp.0.join("😀/f"), b"x").unwrap();
    let mine = rust(&temp.0, &["size-report"]);
    let frozen = super::support::node(&temp.0, &["size-report"]);
    assert_eq!(mine.stdout, frozen.stdout);
}
