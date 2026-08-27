use std::path::{Path, PathBuf};

use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_recover::store::StoreRoot;

use super::budgets::sized_record_json;
use super::common::TempDir;
use super::output_authority::run_recover;
use super::support::build_store;

// ---------------------------------------------------------------------------
// Gate 1 sixth-audit BLOCKER 2: the traversal budget is ONE tracker shared
// across the whole walk — it must NOT reset per directory. Each test builds
// shards that are individually under the per-directory `dir-entries` limit
// but jointly over a global cap. Hard links keep 10⁵-entry fixtures cheap
// (dirents, not data). Removing a tracker's increment makes its test fail:
// no refusal fires.
// ---------------------------------------------------------------------------

/// Hard-link one of eight rotating `templates` into `dir` under `count`
/// names minted by `name`. (Links, not copies: 10⁵-entry fixtures cost
/// dirents, not disk; eight source inodes stay far under the filesystem's
/// per-inode link-count ceiling.)
fn fill_dir(dir: &Path, templates: &[PathBuf], count: u64, name: impl Fn(u64) -> String) {
    std::fs::create_dir_all(dir).unwrap();
    for index in 0..count {
        std::fs::hard_link(
            &templates[(index as usize) % templates.len()],
            dir.join(name(index)),
        )
        .unwrap();
    }
}

/// `count` copies of `content` as rotating link sources (see [`fill_dir`]).
fn templates(base: &Path, label: &str, content: &[u8]) -> Vec<PathBuf> {
    (0..8)
        .map(|index| {
            let path = base.join(format!("{label}-{index}"));
            std::fs::write(&path, content).unwrap();
            path
        })
        .collect()
}

#[test]
fn walk_records_budget_is_operation_wide_not_per_shard() {
    const PER_SHARD: u64 = 21846; // 3 × 21846 = 65538 > 65536 calibrated cap
    let dir = TempDir::new("walk-records-global");
    let store = dir.path().join(".checkpoints");
    let templates = templates(
        dir.path(),
        "record-template",
        b"{\"ts\":\"2026-08-21T02:00:01.000Z\",\"lanes\":{}}",
    );
    for shard in ["aa", "bb", "cc"] {
        fill_dir(
            &store.join("records").join(shard),
            &templates,
            PER_SHARD,
            |index| format!("{shard}{index:062x}.json"),
        );
    }

    let root = StoreRoot::open(&store).expect("open store");
    let err = root
        .list_records(&BudgetPolicy::new())
        .expect_err("over the global cap");
    assert!(
        err.message.contains("fs/budget-exceeded"),
        "{}",
        err.message
    );
    assert!(err.message.contains("'walk-records'"), "{}", err.message);
    assert!(
        err.message.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"),
        "{}",
        err.message
    );
    assert!(
        err.message.contains("--budget walk-records="),
        "{}",
        err.message
    );

    // Raising the GLOBAL role admits the same store.
    let policy = BudgetPolicy::new().with_override("walk-records", 131072);
    let rows = root.list_records(&policy).expect("raised admits");
    assert_eq!(rows.len() as u64, 3 * PER_SHARD);
}

#[test]
fn walk_record_bytes_budget_is_operation_wide_not_per_shard() {
    // 9 records of EXACTLY the per-record 4 MiB `record` budget (each
    // passes individually): 8 × 4 MiB == the 32 MiB global cap exactly, the
    // 9th crosses it.
    const RECORD_SIZE: usize = 4 * 1024 * 1024;
    let dir = TempDir::new("walk-bytes-global");
    let store = dir.path().join(".checkpoints");
    let templates = templates(
        dir.path(),
        "big-record-template",
        sized_record_json(RECORD_SIZE).as_bytes(),
    );
    for (shard, range) in [("aa", 0..3u64), ("bb", 3..6u64), ("cc", 6..9u64)] {
        let shard_dir = store.join("records").join(shard);
        std::fs::create_dir_all(&shard_dir).unwrap();
        for index in range {
            std::fs::hard_link(
                &templates[(index as usize) % templates.len()],
                shard_dir.join(format!("{shard}{index:062x}.json")),
            )
            .unwrap();
        }
    }

    let root = StoreRoot::open(&store).expect("open store");
    let err = root
        .list_records(&BudgetPolicy::new())
        .expect_err("over the global bytes cap");
    assert!(
        err.message.contains("fs/budget-exceeded"),
        "{}",
        err.message
    );
    assert!(
        err.message.contains("'walk-record-bytes'"),
        "{}",
        err.message
    );
    assert!(
        err.message.contains("--budget walk-record-bytes="),
        "{}",
        err.message
    );

    let policy = BudgetPolicy::new().with_override("walk-record-bytes", 64 * 1024 * 1024);
    let rows = root.list_records(&policy).expect("raised admits");
    assert_eq!(rows.len(), 9);
}

#[test]
fn walk_entries_budget_is_operation_wide_not_per_shard() {
    // Entries EXAMINED, none of them records: 3 shards × 43700 non-.json
    // entries = 131100 > 131072 calibrated cap, each shard comfortably
    // under the per-directory 65536 `dir-entries` limit.
    const PER_SHARD: u64 = 43700;
    let dir = TempDir::new("walk-entries-global");
    let store = dir.path().join(".checkpoints");
    let templates = templates(dir.path(), "entry-template", b"x");
    for shard in ["aa", "bb", "cc"] {
        fill_dir(
            &store.join("records").join(shard),
            &templates,
            PER_SHARD,
            |index| format!("f{index:05}.bin"),
        );
    }

    let root = StoreRoot::open(&store).expect("open store");
    let err = root
        .list_records(&BudgetPolicy::new())
        .expect_err("over the global entries cap");
    assert!(
        err.message.contains("fs/budget-exceeded"),
        "{}",
        err.message
    );
    assert!(err.message.contains("'walk-entries'"), "{}", err.message);
    assert!(
        err.message.contains("--budget walk-entries="),
        "{}",
        err.message
    );

    let policy = BudgetPolicy::new().with_override("walk-entries", 262144);
    let rows = root.list_records(&policy).expect("raised admits");
    assert_eq!(rows.len(), 0, "no .json records at all");
}

#[test]
fn armed_walk_override_is_recorded_on_the_receipt() {
    let (dir, _manifest) = build_store();
    let out = dir.path().join("rebuilt");
    let (code, stdout, stderr) = run_recover(&dir, &out, &["--budget", "walk-records=131072"]);
    assert_eq!(code, 0, "stdout: {stdout} stderr: {stderr}");
    assert!(
        stdout.contains("\"budget_overrides\": {\n  \"walk-records\": 131072\n }"),
        "{stdout}"
    );
    // The default run (every other test, and the parity harness) carries no
    // such member.
    let out2 = dir.path().join("rebuilt-2");
    let (code, stdout, _) = run_recover(&dir, &out2, &[]);
    assert_eq!(code, 0);
    assert!(!stdout.contains("budget_overrides"), "{stdout}");
}
