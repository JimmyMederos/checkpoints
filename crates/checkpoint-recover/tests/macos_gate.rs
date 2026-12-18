//! macOS (stage 1a): recovery that writes files (`--out`) refuses, before
//! it reads the store or creates the output; the store is not even needed.

#![cfg(target_os = "macos")]

#[test]
fn recovering_into_a_directory_refuses_on_macos() {
    let base = std::env::temp_dir().join(format!("ckpt-recover-gate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let _cleanup = checkpoint_testdir::TestDir::adopt(base.clone());
    let out = base.join("out");
    let argv: Vec<String> = ["--store", "no-store-here", "--ref", "1", "--out"]
        .iter()
        .map(|s| s.to_string())
        .chain(std::iter::once(out.display().to_string()))
        .collect();
    let code = checkpoint_recover::cli::run_from(&argv, &base);
    assert_eq!(code, 1);
    assert!(!out.exists(), "the output directory was created");
    let _ = std::fs::remove_dir_all(&base);
}
