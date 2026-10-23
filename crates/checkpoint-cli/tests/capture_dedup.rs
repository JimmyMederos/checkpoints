//! Source bytes must go through verified CAS publication even on a dedup.
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;
use ws_sandbox::Sandbox;

fn corrupt_loose_blob(sb: &Sandbox, bytes: &[u8]) {
    let hash = checkpoint_format::sha256_hex(bytes);
    let path = sb.store().join("objects").join(&hash[..2]).join(&hash);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, vec![b'X'; bytes.len()]).unwrap();
}

fn save_and_check(sb: &Sandbox, expected: &[u8]) {
    let out = sb.ckpt(&["save", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let recovered = sb.0.join("recovered");
    sb.restored("main", &recovered);
    assert_eq!(fs::read(recovered.join("data.bin")).unwrap(), expected);
}

#[test]
fn a_cold_capture_repairs_a_corrupt_same_length_dedup_object() {
    let sb = Sandbox::bare("capture-cold-dedup");
    let bytes = vec![b'A'; 1_100_000]; // loose, not packed
    fs::write(sb.project().join("data.bin"), &bytes).unwrap();
    corrupt_loose_blob(&sb, &bytes);
    save_and_check(&sb, &bytes);
}

#[test]
fn a_warm_capture_repairs_a_corrupt_same_length_dedup_object() {
    let sb = Sandbox::bare("capture-warm-dedup");
    let bytes = vec![b'A'; 1_100_000];
    fs::write(sb.project().join("data.bin"), &bytes).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2600));
    let out = sb.ckpt(&["save"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    corrupt_loose_blob(&sb, &bytes);
    save_and_check(&sb, &bytes);
}

#[test]
fn unchanged_capture_deduplicates_without_rewriting_the_loose_blob() {
    let sb = Sandbox::bare("capture-no-rewrite");
    let bytes = vec![b'A'; 1_100_000];
    fs::write(sb.project().join("data.bin"), &bytes).unwrap();
    let out = sb.ckpt(&["save"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let hash = checkpoint_format::sha256_hex(&bytes);
    let path = sb.store().join("objects").join(&hash[..2]).join(&hash);
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let before = fs::metadata(&path).unwrap().modified().unwrap();
    save_and_check(&sb, &bytes);
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), before);
}
