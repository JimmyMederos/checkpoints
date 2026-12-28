use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_capture::{
    size_report, IgnoreSet, SizeCategory, SizeReport, SizeReportRequest, SizeSuggestion,
    WalkBudgets,
};
use checkpoint_fs::PlatformRootedDir;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(std::env::temp_dir()).unwrap();
        let path = std::env::temp_dir().join(format!(
            "ckpt-size-report-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

#[test]
fn public_surface_and_ordinary_accounting_are_exact() {
    let function = size_report::<checkpoint_fs::PlatformDir>;
    let _: fn(
        &std::path::Path,
        &PlatformRootedDir,
        SizeReportRequest,
    ) -> Result<SizeReport, checkpoint_format::CheckpointError> = function;

    let temp = TempDir::new("ordinary");
    fs::create_dir(temp.path().join("large")).unwrap();
    fs::create_dir(temp.path().join("small")).unwrap();
    fs::create_dir(temp.path().join("target")).unwrap();
    fs::write(temp.path().join("root.txt"), b"123").unwrap();
    fs::write(temp.path().join("large/a"), vec![0_u8; 10]).unwrap();
    fs::write(temp.path().join("large/b"), vec![0_u8; 5]).unwrap();
    fs::write(temp.path().join("small/c"), b"1").unwrap();
    fs::write(temp.path().join("target/o"), vec![0_u8; 7]).unwrap();
    let root = PlatformRootedDir::open(temp.path()).unwrap();

    let request = SizeReportRequest {
        store_root: None::<PathBuf>,
        floor_paths: Vec::<PathBuf>::new(),
        ignore: Some(IgnoreSet::none()),
        limit: 10.0_f64,
        budgets: WalkBudgets::default(),
    };
    let report = size_report(temp.path(), &root, request).unwrap();
    assert_eq!(report.total_bytes.get(), 26.0);
    assert_eq!(report.total_files.get(), 5.0);
    assert_eq!(
        report
            .directories
            .iter()
            .map(|row| (row.path.as_str(), row.bytes.get(), row.files.get()))
            .collect::<Vec<_>>(),
        vec![
            ("large", 15.0, 2.0),
            ("target", 7.0, 1.0),
            (".", 3.0, 1.0),
            ("small", 1.0, 1.0)
        ]
    );
    // Size alone suggests nothing: only the build-output directory is a
    // candidate, with the reason it is one.
    assert_eq!(report.suggestions.len(), 1);
    assert_eq!(report.suggestions[0].pattern, "/target/");
    assert_eq!(report.suggestions[0].bytes.get(), 7.0);
    assert_eq!(report.suggestions[0].files.get(), 1.0);
    assert_eq!(
        report.suggestions[0].reason,
        "Cargo build output, rebuilt by `cargo build`"
    );
    assert_eq!(report.root_id.len(), 3 + 32);
    assert!(report.root_id.starts_with("r2-"));
    assert!(report.root_id["r2-".len()..]
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)));
    assert_eq!(report.ignore_file, ".ckptignore");
    assert!(!report.applied);

    let _: SizeCategory = report.directories[0].clone();
    let _: SizeSuggestion = report.suggestions[0].clone();
}

#[test]
fn ignore_boundary_limit_and_empty_shape_are_owned_by_capture() {
    let temp = TempDir::new("boundary");
    fs::create_dir(temp.path().join("kept")).unwrap();
    fs::create_dir(temp.path().join("ignored")).unwrap();
    fs::create_dir(temp.path().join(".checkpoints")).unwrap();
    fs::write(temp.path().join("kept/a"), b"1234").unwrap();
    fs::write(temp.path().join("ignored/a"), b"12345").unwrap();
    fs::write(temp.path().join(".checkpoints/store.json"), vec![0_u8; 20]).unwrap();
    fs::write(temp.path().join(".ckptignore"), b"ignored\n").unwrap();
    let root = PlatformRootedDir::open(temp.path()).unwrap();
    let report = size_report(
        temp.path(),
        &root,
        SizeReportRequest {
            store_root: Some(temp.path().join(".checkpoints")),
            ignore: Some(IgnoreSet::from_text("ignored\n.ckptignore\n")),
            limit: 1.0,
            ..SizeReportRequest::default()
        },
    )
    .unwrap();
    assert_eq!(report.total_bytes.get(), 4.0);
    assert_eq!(report.total_files.get(), 1.0);
    assert_eq!(report.directories.len(), 1);
    assert_eq!(report.directories[0].path, "kept");

    let empty = TempDir::new("empty");
    let empty_root = PlatformRootedDir::open(empty.path()).unwrap();
    let report = size_report(empty.path(), &empty_root, SizeReportRequest::default()).unwrap();
    assert_eq!(report.total_bytes.get(), 0.0);
    assert_eq!(report.total_files.get(), 0.0);
    assert!(report.directories.is_empty());
    assert!(report.suggestions.is_empty());
}

// Unix only: the fixture is 8192 files of 1 TiB made with `set_len`, which is
// sparse on ext4/xfs/btrfs/tmpfs but is real allocation on NTFS (a file is not
// sparse until FSCTL_SET_SPARSE marks it), where it fails with "not enough
// space on the disk". The rounding arithmetic itself is platform-independent.
#[cfg(unix)]
#[test]
fn sparse_large_totals_follow_javascript_addition_rounding() {
    let temp = TempDir::new("large-number");
    // The true total is 2^53 + 1, which an f64 sum rounds (ties to even) to
    // 2^53. It is built from 8192 sparse files of 1 TiB plus one byte, because
    // no single file this size is accepted by every common filesystem (ext4
    // caps a file at 16 TiB). Every partial sum below the last addition is
    // exact, so the result does not depend on the walk order.
    const TIB: u64 = 1 << 40;
    for i in 0..8192 {
        fs::File::create(temp.path().join(format!("big-{i:04}")))
            .unwrap()
            .set_len(TIB)
            .unwrap();
    }
    fs::File::create(temp.path().join("one"))
        .unwrap()
        .set_len(1)
        .unwrap();
    let root = PlatformRootedDir::open(temp.path()).unwrap();
    let report = size_report(
        temp.path(),
        &root,
        SizeReportRequest {
            ignore: Some(IgnoreSet::none()),
            ..SizeReportRequest::default()
        },
    )
    .unwrap();
    assert_eq!(report.total_bytes.get(), 9_007_199_254_740_992.0);
    assert_eq!(report.directories[0].bytes.get(), 9_007_199_254_740_992.0);
}
