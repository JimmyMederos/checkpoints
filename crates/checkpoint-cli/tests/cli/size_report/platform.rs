use std::fs;

use super::support::{rust, TempDir};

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
