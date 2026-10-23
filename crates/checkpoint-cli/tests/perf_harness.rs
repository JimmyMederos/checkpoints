//! Exercise the checked-in portable benchmark against the actual CLI.
#[path = "../../../scripts/perf/main.rs"]
#[allow(dead_code, unused_imports)]
mod harness;

#[test]
fn real_cli_smoke_comparison_checks_samples_content_and_receipts() {
    let run = harness::smoke(
        std::path::Path::new(env!("CARGO_BIN_EXE_ckpt")),
        &std::env::temp_dir(),
    )
    .unwrap();
    assert!(run.join("SUCCESS").is_file());
    assert!(!run.join("FAILED.txt").exists());
    assert_eq!(
        std::fs::read_to_string(run.join("samples.tsv"))
            .unwrap()
            .lines()
            .count(),
        25
    );
    assert_eq!(
        std::fs::read_to_string(run.join("summary.tsv"))
            .unwrap()
            .lines()
            .count(),
        13
    );
    assert_eq!(
        std::fs::read_to_string(run.join("pairs.tsv"))
            .unwrap()
            .lines()
            .count(),
        13
    );
    let metadata = std::fs::read_to_string(run.join("metadata.txt")).unwrap();
    assert!(metadata.contains("binary_0_sha256_after="));
    assert!(metadata.contains("binary_1_sha256_after="));
    eprintln!(
        "retained portable harness smoke evidence: {}",
        run.display()
    );
}
