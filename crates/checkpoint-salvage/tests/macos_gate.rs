//! macOS (stage 1a): reconstruction into `--dest` refuses
//! (`recover/unsupported-on-macos`) and creates nothing; the read-only
//! assessment is what runs there.

#![cfg(target_os = "macos")]

use std::process::Command;

#[test]
fn reconstructing_into_a_directory_refuses_on_macos() {
    let base = std::env::temp_dir().join(format!("ckpt-salvage-gate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let _cleanup = checkpoint_testdir::TestDir::adopt(base.clone());
    let store = base.join("store");
    std::fs::create_dir_all(&store).unwrap();
    let dest = base.join("dest");
    let output = Command::new(env!("CARGO_BIN_EXE_checkpoint-salvage"))
        .arg(&store)
        .arg("--dest")
        .arg(&dest)
        .output()
        .expect("spawn checkpoint-salvage");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "{stdout}");
    assert!(stdout.contains("recover/unsupported-on-macos"), "{stdout}");
    assert!(!dest.exists(), "the destination was created");
    let _ = std::fs::remove_dir_all(&base);
}
