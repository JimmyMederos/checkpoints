//! A replay may already see its intended tip after publication returned EIO.
#![cfg(unix)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use checkpoint_format::JsonValue;
use checkpoint_fs::{directory_sync_test::observe, PlatformRootedDir};
use checkpoint_history::StoreReader;
use checkpoint_store::{checkpoint, init_store, redo, undo, CheckpointArgs, Publisher};

#[test]
fn undo_and_redo_retry_the_head_barrier_before_appending() {
    let root = std::env::temp_dir().join(format!("ckpt-history-barrier-{}", std::process::id()));
    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = checkpoint_testdir::remove_tree(&self.0);
        }
    }
    let scratch = Scratch(root);
    let (root, now) = (&scratch.0, || 1_787_000_000_000);
    init_store(root, "proj", "root", now).unwrap();
    let publisher = Publisher::open(root).unwrap();
    let save = |message: &str| {
        let mut args = CheckpointArgs::new(Vec::new(), "2026-08-17T20:53:20.000Z");
        args.message = Some(message);
        checkpoint(&publisher, "proj", "root", now, &args)
            .unwrap()
            .record
            .id()
            .to_string()
    };
    let first = save("first");
    let second = save("second");
    assert_ne!(first, second);
    let reader = StoreReader::new(root);
    let heads_dir = PlatformRootedDir::open(&root.join("heads")).unwrap();
    let heads_id = heads_dir.identity();

    for (kind, expected_tip) in [("undo", first), ("redo", second)] {
        let journal_before = std::fs::read(reader.journal.file()).unwrap();
        let rows_before = reader.journal.entries().unwrap();
        let fail = Arc::new(AtomicBool::new(true));
        let attempts = Arc::new(AtomicUsize::new(0));
        let _hook = observe({
            let fail = Arc::clone(&fail);
            let attempts = Arc::clone(&attempts);
            move |id| {
                if id == heads_id {
                    attempts.fetch_add(1, Ordering::Relaxed);
                    if fail.load(Ordering::Relaxed) {
                        return Err(std::io::Error::from_raw_os_error(5)); // EIO
                    }
                }
                Ok(())
            }
        });
        let replay = || match kind {
            "undo" => undo(&publisher, now, false).map(drop),
            "redo" => redo(&publisher, now).map(drop),
            _ => unreachable!(),
        };
        for attempt in 1..=2 {
            assert_eq!(replay().unwrap_err().code, "EIO");
            assert_eq!(attempts.load(Ordering::Relaxed), attempt);
            let head = reader.heads.read("main").unwrap();
            assert_eq!(
                head.as_object()
                    .unwrap()
                    .get("checkpoint_id")
                    .and_then(JsonValue::as_str),
                Some(expected_tip.as_str()),
                "{kind}: the rename must already be visible before its failed sync"
            );
            assert_eq!(
                std::fs::read(reader.journal.file()).unwrap(),
                journal_before
            );
        }

        fail.store(false, Ordering::Relaxed);
        replay().unwrap();
        assert_eq!(attempts.load(Ordering::Relaxed), 3);
        let rows = reader.journal.entries().unwrap();
        assert_eq!(&rows[..rows_before.len()], rows_before);
        assert_eq!(rows.len(), rows_before.len() + 1);
        assert_eq!(
            rows.last()
                .unwrap()
                .as_object()
                .unwrap()
                .get("kind")
                .and_then(JsonValue::as_str),
            Some(kind)
        );
    }
}
