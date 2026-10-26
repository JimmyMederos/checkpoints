#![cfg(feature = "broker-prototype")]

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::profile::{self, Metric};

#[cfg(target_os = "linux")]
mod support;

fn row(summary: &JsonObject, name: &str) -> JsonObject {
    summary
        .get("metrics")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .filter_map(JsonValue::as_object)
        .find(|row| row.get("name").and_then(JsonValue::as_str) == Some(name))
        .unwrap()
        .clone()
}
fn number(row: &JsonObject, key: &str) -> i64 {
    row.get(key).and_then(JsonValue::as_int).unwrap()
}

// One test owns this fresh process's one-way opt-in and counters. No
// timing thresholds, sleeps or ambient environment are required.
// Linux also exercises real syncs through the selected backend.
#[test]
fn opt_in_nested_thread_and_bounded_failure_accounting() {
    assert!(profile::summary().is_none());
    drop(profile::span(Metric::Command));
    assert!(profile::summary().is_none());
    drop(profile::sync_context(Metric::JournalProgressPublish));
    assert!(profile::summary().is_none());
    profile::enable();
    let command = profile::span(Metric::Command);
    {
        let _journal = profile::span(Metric::JournalProgressPublish);
        drop(profile::sync_span(true));
        drop(profile::sync_span(false));
    }
    drop(profile::span(Metric::FixturePause));
    // A worker has its own stack, so its child time is not subtracted from the
    // caller. Aggregates still contain the worker's operation and sync count.
    std::thread::spawn(|| {
        let _blob = profile::span(Metric::BlobPublish);
        drop(profile::sync_span(true));
    })
    .join()
    .unwrap();
    drop(command);
    let summary = profile::summary().unwrap();
    assert_eq!(
        summary.get("complete").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        summary.get("inconsistent").and_then(JsonValue::as_bool),
        Some(false)
    );
    assert_eq!(
        summary.get("truncated").and_then(JsonValue::as_bool),
        Some(false)
    );
    assert_eq!(number(&summary, "active_spans"), 0);
    let command = row(&summary, "command");
    let journal = row(&summary, "journal_progress_publish");
    let pause = row(&summary, "fixture_pause");
    assert_eq!(number(&command, "count"), 1);
    assert_eq!(number(&journal, "count"), 1);
    assert_eq!(number(&pause, "count"), 1);
    assert_eq!(number(&row(&summary, "journal_file_sync"), "count"), 1);
    assert_eq!(number(&row(&summary, "journal_directory_sync"), "count"), 1);
    assert_eq!(number(&row(&summary, "blob_file_sync"), "count"), 1);
    assert_eq!(number(&row(&summary, "file_sync"), "count"), 0);
    assert_eq!(
        number(&command, "exclusive_ns"),
        number(&command, "inclusive_ns")
            - number(&journal, "inclusive_ns")
            - number(&pause, "inclusive_ns")
    );
    for value in summary
        .get("metrics")
        .and_then(JsonValue::as_array)
        .unwrap()
    {
        let metric = value.as_object().unwrap();
        assert!(number(metric, "exclusive_ns") <= number(metric, "inclusive_ns"));
        assert!(number(metric, "exclusive_ns") >= 0);
    }
    #[cfg(target_os = "linux")]
    {
        let temp = support::TempDir::new("profile-real-file-syncs");
        let root = checkpoint_fs::PlatformRootedDir::open(temp.path()).unwrap();
        {
            let _plan = profile::span(Metric::PlanPublish);
            root.create_file_exclusive_durable("plan", b"immutable plan")
                .unwrap()
                .unwrap();
        }
        let witness = {
            let _claim = profile::span(Metric::LockAcquire);
            root.create_file_exclusive_durable("guard", b"lock owner")
                .unwrap()
                .unwrap()
        };
        {
            let _release = profile::span(Metric::LockRelease);
            let staged = root
                .stage_witnessed_removal("guard", "released", &witness)
                .unwrap()
                .unwrap();
            root.finish_staged_removal(&staged).unwrap();
        }
        let summary = profile::summary().unwrap();
        // One synthetic journal sync above plus the actual immutable-plan sync.
        assert_eq!(number(&row(&summary, "journal_file_sync"), "count"), 2);
        // Claim and the release's truncate barrier each sync a held file.
        let lock_files = row(&summary, "lock_file_sync");
        assert_eq!(number(&lock_files, "count"), 2);
        // File-sync scopes contain only the call, so directory sync is not
        // accidentally nested in (or charged to) a file-sync row.
        assert_eq!(
            number(&lock_files, "inclusive_ns"),
            number(&lock_files, "exclusive_ns")
        );
        assert!(number(&row(&summary, "lock_directory_sync"), "count") >= 2);
        assert_eq!(
            std::fs::read(temp.path().join("plan")).unwrap(),
            b"immutable plan"
        );
        assert_eq!(
            std::fs::metadata(temp.path().join("released"))
                .unwrap()
                .len(),
            0
        );
    }
    // A worker context adds no timed frame/counter and restores lexically.
    let before = profile::summary().unwrap();
    std::thread::spawn(|| {
        let _context = profile::sync_context(Metric::JournalProgressPublish);
        {
            let _nested = profile::sync_context(Metric::JournalProgressPublish);
            drop(profile::sync_span(true));
        }
        drop(profile::sync_span(false));
    })
    .join()
    .unwrap();
    // Outside the worker context, this is an ordinary unclassified sync.
    drop(profile::sync_span(true));
    let after = profile::summary().unwrap();
    assert_eq!(
        number(&row(&after, "journal_progress_publish"), "count"),
        number(&row(&before, "journal_progress_publish"), "count")
    );
    assert_eq!(
        number(&row(&after, "journal_file_sync"), "count"),
        number(&row(&before, "journal_file_sync"), "count") + 1
    );
    assert_eq!(
        number(&row(&after, "journal_directory_sync"), "count"),
        number(&row(&before, "journal_directory_sync"), "count") + 1
    );
    assert_eq!(
        number(&row(&after, "file_sync"), "count"),
        number(&row(&before, "file_sync"), "count") + 1
    );
    assert_eq!(number(&after, "active_spans"), 0);
    assert_eq!(
        after.get("inconsistent").and_then(JsonValue::as_bool),
        Some(false)
    );
    let verification = profile::span(Metric::Verification);
    {
        let _context = profile::sync_context(Metric::JournalProgressPublish);
        drop(profile::sync_span(false));
    }
    drop(verification);
    let nested = profile::summary().unwrap();
    assert_eq!(number(&nested, "active_spans"), 0);
    assert_eq!(
        nested.get("inconsistent").and_then(JsonValue::as_bool),
        Some(false)
    );
    // Nesting beyond the fixed stack is diagnostic uncertainty, never a panic
    // or a refusal of the operation being observed. Drop in lexical order.
    let mut spans = Vec::new();
    for _ in 0..65 {
        spans.push(profile::span(Metric::Command));
    }
    assert_eq!(
        profile::summary()
            .unwrap()
            .get("complete")
            .and_then(JsonValue::as_bool),
        Some(false)
    );
    while let Some(span) = spans.pop() {
        drop(span);
    }
    let summary = profile::summary().unwrap();
    assert_eq!(number(&summary, "active_spans"), 0);
    assert_eq!(
        summary.get("inconsistent").and_then(JsonValue::as_bool),
        Some(true)
    );
}
