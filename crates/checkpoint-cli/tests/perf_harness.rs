//! Exercise the checked-in portable benchmark against the actual CLI.
#[path = "../../../scripts/perf/main.rs"]
#[allow(dead_code, unused_imports)]
mod harness;

#[test]
fn real_cli_smoke_comparison_checks_samples_content_and_receipts() {
    // The driver retains every run it makes; this parent takes it away when
    // the test passes and keeps it, with its logs, for a diagnosis when the
    // test fails.
    let parent = checkpoint_testdir::TestDir::new("ckpt-perf-smoke").keep_on_failure();
    let run = harness::smoke(std::path::Path::new(env!("CARGO_BIN_EXE_ckpt")), &parent).unwrap();
    assert!(run.join("SUCCESS").is_file());
    assert!(!run.join("FAILED.txt").exists());
    assert_eq!(
        std::fs::read_to_string(run.join("samples.tsv"))
            .unwrap()
            .lines()
            .count(),
        25
    );
    let raw = std::fs::read_to_string(run.join("samples.tsv")).unwrap();
    let rows: Vec<Vec<_>> = raw
        .lines()
        .skip(1)
        .map(|line| line.split('\t').collect())
        .collect();
    for group in rows.as_chunks::<8>().0 {
        let observed: Vec<_> = group
            .iter()
            .map(|row| (row[1], row[2], row[3], row[4]))
            .collect();
        assert_eq!(
            observed,
            [
                ("save", "0", "0", "0"),
                ("diff", "0", "0", "0"),
                ("save", "1", "0", "1"),
                ("diff", "1", "0", "1"),
                ("save", "1", "1", "0"),
                ("diff", "1", "1", "0"),
                ("save", "0", "1", "1"),
                ("diff", "0", "1", "1"),
            ]
        );
        assert!(group
            .iter()
            .all(|row| row[0] == group[0][0] && row[5].parse::<u128>().unwrap() > 0));
    }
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
