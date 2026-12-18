#![cfg(all(test, windows))]

use std::ffi::OsStr;
use std::io;

use super::DirHandle;
use super::{WinDir, ENTRIES_LIMITED_READ};

/// The seam-3 leg proof: `entries_limited` is incremental on this
/// backend — the FindNextFile walk STOPS at the (limit + 1)-th entry
/// instead of materializing the whole listing (the std_impl
/// `bounded_enumeration_stops_reading_at_the_limit` discipline).
#[test]
fn entries_limited_stops_reading_at_the_limit() {
    let base =
        std::env::temp_dir().join(format!("checkpoint-fs-win-entries-{}", std::process::id()));
    let dir = base.join("wide");
    std::fs::create_dir_all(&dir).unwrap();
    let _guard = checkpoint_testdir::TestDir::adopt(&base);
    const TOTAL: u64 = 100;
    const LIMIT: u64 = 10;
    for index in 0..TOTAL {
        std::fs::write(dir.join(format!("f{index:03}")), b"x").unwrap();
    }
    let root = WinDir::open_root(&base).unwrap();
    let wide = root.open_subdir(OsStr::new("wide")).unwrap();
    let before = ENTRIES_LIMITED_READ.load(std::sync::atomic::Ordering::Relaxed);
    let err = wide.entries_limited(LIMIT).unwrap_err();
    let mid = ENTRIES_LIMITED_READ.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(err.kind(), io::ErrorKind::QuotaExceeded, "{err}");
    assert!(
        mid - before <= LIMIT + 1,
        "consumed {} entries for a limit of {LIMIT}",
        mid - before
    );
    // At the true cardinality, enumeration succeeds.
    let entries = wide.entries_limited(TOTAL).unwrap();
    assert_eq!(entries.len() as u64, TOTAL);
    std::fs::remove_dir_all(&base).ok();
}
