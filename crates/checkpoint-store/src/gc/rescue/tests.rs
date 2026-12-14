//! The re-check under the held authority: heads planned for closing but
//! changed between plan and removal are SKIPPED with a reason, recorded
//! in the run's receipts, and never removed.

use super::execute::{close_with_budget, decision_row, progress_row};
use super::*;
use crate::gc::receipts::{write_rows, PendingRun};
use std::path::{Path, PathBuf};

const TIP: &str = "98415d06c14e0ee2492f8dfb17c09761fbac2a82542db4609cabba0c30b84d5d";
const OTHER: &str = "982971861fd429ef7b0ccccf101f0fb8094a54734ab130870c9c208a2480e938";

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn head_text(name: &str, id: &str, created: &str, rescue: bool, promoted: bool) -> String {
    let stamp = if rescue { ",\"rescue\":true" } else { "" };
    format!(
            "{{\"checkpoint_id\":\"{id}\",\"created_at\":\"{created}\",\"forked_from\":\"main\",\"name\":\"{name}\",\"promoted\":{promoted},\"updated_at\":\"{created}\"{stamp}}}"
        )
}

/// A scratch copy of the full-lanes fixture with 10 stamped rescue heads.
fn store(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "gc-rescue-unit-{label}-{}-{}-{}",
        std::process::id(),
        {
            // The clock alone is not unique (a coarse Windows timer gives two
            // parallel tests the same reading); this counter is.
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        },
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&root).unwrap();
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../checkpoint-conformance/fixtures/full-lanes"),
        &root,
    );
    for index in 0..10 {
        let name = format!("pre-main-{index:02}");
        std::fs::write(
            root.join(format!("heads/{name}.json")),
            head_text(
                &name,
                TIP,
                &format!("2026-02-01T00:00:{index:02}.000Z"),
                true,
                false,
            ),
        )
        .unwrap();
    }
    root
}

fn now() -> f64 {
    4_102_444_800_000.0
}

fn progress(root: &Path) -> Vec<(String, String, Option<String>)> {
    let run = std::fs::read_dir(root.join("gc"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::read_to_string(run.join(HEADS_FILE))
        .unwrap()
        .lines()
        .map(|line| parse_plain_json(line).unwrap().into_object().unwrap())
        .filter(|row| row.get("record_type") == Some(&JsonValue::from("checkpoint-gc-head-closed")))
        .map(|row| {
            let text = |key: &str| row.get(key).and_then(JsonValue::as_str).map(str::to_string);
            (
                text("head").unwrap(),
                text("outcome").unwrap(),
                text("reason"),
            )
        })
        .collect()
}

/// Plan, let `change` run, then close; returns the root and the outcome.
fn closing_after(label: &str, change: impl FnOnce(&Path)) -> (PathBuf, RescueOutcome) {
    let root = store(label);
    let authority = PlatformRootedDir::open(&root).unwrap();
    let reader = StoreReader::from_authority(&root, &authority).unwrap();
    let planned = plan(&authority, &reader, 8, 30, now()).unwrap();
    let names: Vec<_> = planned.close.iter().map(|row| row.name.as_str()).collect();
    assert_eq!(names, ["pre-main-00", "pre-main-01"]);
    change(&root);
    let outcome = close(&authority, &reader, "run_x", &planned, now()).unwrap();
    (root, outcome)
}

fn skipped(outcome: &RescueOutcome) -> Vec<(&str, &str)> {
    outcome
        .skipped
        .iter()
        .map(|row| (row.name.as_str(), row.reason))
        .collect()
}

#[test]
fn head_close_admits_what_fits_and_later_runs_make_progress() {
    use crate::gc::receipts::line;
    use checkpoint_fs::ByteBudget;

    let root = store("head-receipt-budget");
    let authority = PlatformRootedDir::open(&root).unwrap();
    let reader = StoreReader::from_authority(&root, &authority).unwrap();
    let planned = plan(&authority, &reader, 8, 30, now()).unwrap();
    assert_eq!(planned.close.len(), 2);
    // What one head costs: its decision plus its worst-case progress row.
    let cost = |run: &str, planned: &RescuePlan, rank: usize| {
        let row = &planned.close[rank];
        let decision = line(decision_row(run, planned, rank, row)).unwrap().len();
        let progress = line(progress_row(
            run,
            &row.name,
            &row.checkpoint_id,
            "left-in-place",
            Some("interrupted-before-removal"),
            i64::MIN as f64,
        ))
        .unwrap()
        .len();
        (decision, (decision + progress) as u64)
    };

    // Not even the first head fits: refuse before creating the run or
    // touching any head.
    let (first_decision, first_cost) = cost("budget-1", &planned, 0);
    let error = close_with_budget(
        &authority,
        &reader,
        "budget-1",
        &planned,
        now(),
        ByteBudget::custom("gc-receipt", first_decision as u64),
    )
    .err()
    .expect("the first decision fits but leaves no room for its progress");
    assert_eq!(error.code, "fs/budget-exceeded");
    assert!(!root.join("gc").exists());
    for row in &planned.close {
        assert!(root.join(head_rel(&row.name).unwrap()).is_file());
    }

    // Room for exactly one head: close it and defer the other.
    let outcome = close_with_budget(
        &authority,
        &reader,
        "budget-1",
        &planned,
        now(),
        ByteBudget::custom("gc-receipt", first_cost),
    )
    .unwrap();
    assert_eq!(outcome.closed.len(), 1);
    assert_eq!(outcome.deferred.len(), 1);
    assert_eq!(outcome.closed[0].0, planned.close[0].name);
    assert_eq!(outcome.deferred[0].0, planned.close[1].name);
    assert!(!root
        .join(head_rel(&planned.close[0].name).unwrap())
        .exists());
    assert!(root
        .join(head_rel(&planned.close[1].name).unwrap())
        .is_file());

    // The next run, under the same small budget, closes the deferred head.
    let reader = StoreReader::from_authority(&root, &authority).unwrap();
    let replanned = plan(&authority, &reader, 8, 30, now()).unwrap();
    assert_eq!(replanned.close.len(), 1);
    assert_eq!(replanned.close[0].name, planned.close[1].name);
    let (_, second_cost) = cost("budget-2", &replanned, 0);
    let outcome = close_with_budget(
        &authority,
        &reader,
        "budget-2",
        &replanned,
        now(),
        ByteBudget::custom("gc-receipt", first_cost.max(second_cost)),
    )
    .unwrap();
    assert_eq!(outcome.closed.len(), 1);
    assert!(outcome.deferred.is_empty());
    assert!(!root
        .join(head_rel(&planned.close[1].name).unwrap())
        .exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn gc_syncs_the_run_and_gc_directory_entries_before_receipts() {
    use crate::gc::{garbage_collect, GcRequest};
    use checkpoint_fs::{directory_sync_test::observe, HandleIdentity};
    use std::os::unix::fs::MetadataExt;
    use std::sync::{Arc, Mutex};

    for close_rescues in [false, true] {
        for failure in [Some("gc"), Some("root"), None] {
            let root = store("run-parent-sync");
            let rescue = root.join("heads/pre-main-00.json");
            if !close_rescues {
                for index in 0..10 {
                    std::fs::remove_file(root.join(format!("heads/pre-main-{index:02}.json")))
                        .unwrap();
                }
            }
            let root_id = PlatformRootedDir::open(&root).unwrap().identity();
            let gc = root.join("gc");
            assert!(!gc.exists());
            let observed = Arc::new(Mutex::new(Vec::new()));
            let hook = {
                let gc = gc.clone();
                let observed = Arc::clone(&observed);
                observe(move |dir| {
                    let Ok(meta) = std::fs::metadata(&gc) else {
                        return Ok(());
                    };
                    let gc_id = HandleIdentity {
                        device: meta.dev(),
                        inode: u128::from(meta.ino()),
                    };
                    let mut observed = observed.lock().unwrap();
                    let parent = match observed.as_slice() {
                        [] if dir == gc_id => "gc",
                        ["gc"] if dir == root_id && failure != Some("gc") => "root",
                        _ => return Ok(()),
                    };
                    let run = std::fs::read_dir(&gc)
                        .unwrap()
                        .next()
                        .unwrap()
                        .unwrap()
                        .path();
                    assert_eq!(
                        std::fs::read_dir(run).unwrap().count(),
                        0,
                        "before receipts"
                    );
                    observed.push(parent);
                    if failure == Some(parent) {
                        return Err(std::io::Error::from_raw_os_error(5)); // EIO
                    }
                    Ok(())
                })
            };
            let result = garbage_collect(GcRequest {
                root: root.clone(),
                consented: true,
                project_id: None,
            });
            drop(hook);
            let run = std::fs::read_dir(gc)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            if failure.is_some() {
                assert_eq!(result.unwrap_err().code, "EIO");
                assert_eq!(std::fs::read_dir(run).unwrap().count(), 0);
                assert_eq!(rescue.exists(), close_rescues);
            } else {
                result.unwrap();
                assert!(run.join("done.json").is_file());
                assert_eq!(run.join(HEADS_FILE).is_file(), close_rescues);
            }
            assert_eq!(
                *observed.lock().unwrap(),
                if failure == Some("gc") {
                    vec!["gc"]
                } else {
                    vec!["gc", "root"]
                },
            );
            std::fs::remove_dir_all(root).unwrap();
        }
    }
}

#[test]
fn a_head_whose_tip_moved_since_the_plan_is_skipped_and_the_other_still_closes() {
    let (root, outcome) = closing_after("moved", |root| {
        std::fs::write(
            root.join("heads/pre-main-00.json"),
            head_text(
                "pre-main-00",
                OTHER,
                "2026-02-01T00:00:00.000Z",
                true,
                false,
            ),
        )
        .unwrap();
    });
    assert_eq!(skipped(&outcome), [("pre-main-00", "tip-moved")]);
    assert_eq!(outcome.closed.len(), 1);
    assert!(root.join("heads/pre-main-00.json").exists());
    assert!(!root.join("heads/pre-main-01.json").exists());
    assert_eq!(
        progress(&root),
        vec![
            (
                "pre-main-00".into(),
                "skipped".into(),
                Some("tip-moved".into())
            ),
            ("pre-main-01".into(), "closed".into(), None),
        ]
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_head_promoted_since_the_plan_is_skipped() {
    let (root, outcome) = closing_after("promoted", |root| {
        std::fs::write(
            root.join("heads/pre-main-00.json"),
            head_text("pre-main-00", TIP, "2026-02-01T00:00:00.000Z", true, true),
        )
        .unwrap();
    });
    assert_eq!(skipped(&outcome), [("pre-main-00", "promoted")]);
    assert!(root.join("heads/pre-main-00.json").exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_head_already_gone_is_skipped_with_a_reason_not_an_error() {
    let (root, outcome) = closing_after("absent", |root| {
        std::fs::remove_file(root.join("heads/pre-main-00.json")).unwrap();
    });
    assert_eq!(skipped(&outcome), [("pre-main-00", "already-absent")]);
    assert_eq!(outcome.closed.len(), 1);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_head_that_became_current_is_skipped() {
    let (root, outcome) = closing_after("current", |root| {
        std::fs::write(
            root.join("current-head.json"),
            "{\"name\":\"pre-main-00\",\"updated_at\":\"2026-02-02T00:00:00.000Z\"}",
        )
        .unwrap();
    });
    assert_eq!(skipped(&outcome), [("pre-main-00", "current")]);
    assert!(root.join("heads/pre-main-00.json").exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_head_that_lost_its_stamp_is_skipped() {
    let (root, outcome) = closing_after("unstamped", |root| {
        std::fs::write(
            root.join("heads/pre-main-01.json"),
            head_text("pre-main-01", TIP, "2026-02-01T00:00:01.000Z", false, false),
        )
        .unwrap();
    });
    assert_eq!(skipped(&outcome), [("pre-main-01", "not-a-rescue-head")]);
    assert!(root.join("heads/pre-main-01.json").exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_unparseable_head_is_skipped_never_removed() {
    let (root, outcome) = closing_after("garbage", |root| {
        std::fs::write(root.join("heads/pre-main-00.json"), "{ torn").unwrap();
    });
    assert_eq!(skipped(&outcome), [("pre-main-00", "unreadable")]);
    assert_eq!(
        std::fs::read(root.join("heads/pre-main-00.json")).unwrap(),
        b"{ torn"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn reconcile_settles_decisions_an_interrupted_run_never_recorded() {
    let root = store("reconcile");
    let authority = PlatformRootedDir::open(&root).unwrap();
    let reader = StoreReader::from_authority(&root, &authority).unwrap();
    let planned = plan(&authority, &reader, 8, 30, now()).unwrap();
    // Simulate the interrupted run: decisions durable, 00 removed (the
    // unlink-before-progress window), 01 untouched, no progress rows.
    authority.ensure_dir_all("gc/run_x").unwrap();
    let rows: Vec<JsonValue> = planned
        .close
        .iter()
        .enumerate()
        .map(|(rank, row)| decision_row("run_x", &planned, rank, row))
        .collect();
    write_rows(&authority, "gc/run_x/heads.jsonl", &rows).unwrap();
    std::fs::remove_file(root.join("heads/pre-main-00.json")).unwrap();
    let pending = vec![PendingRun {
        run: "run_x".to_string(),
        decisions: Vec::new(),
        packs: Vec::new(),
    }];
    reconcile_pending(&authority, &pending, now()).unwrap();
    // Idempotent: a second settle appends nothing.
    reconcile_pending(&authority, &pending, now()).unwrap();
    let settled: Vec<_> = std::fs::read_to_string(root.join("gc/run_x/heads.jsonl"))
        .unwrap()
        .lines()
        .map(|line| parse_plain_json(line).unwrap().into_object().unwrap())
        .filter(|row| row.get("record_type") == Some(&JsonValue::from("checkpoint-gc-head-closed")))
        .map(|row| {
            (
                row.get("head")
                    .and_then(JsonValue::as_str)
                    .unwrap()
                    .to_string(),
                row.get("outcome")
                    .and_then(JsonValue::as_str)
                    .unwrap()
                    .to_string(),
                row.get("reason")
                    .and_then(JsonValue::as_str)
                    .unwrap()
                    .to_string(),
            )
        })
        .collect();
    assert_eq!(
        settled,
        vec![
            (
                "pre-main-00".to_string(),
                "closed".to_string(),
                "removed-by-interrupted-run".to_string()
            ),
            (
                "pre-main-01".to_string(),
                "left-in-place".to_string(),
                "interrupted-before-removal".to_string()
            ),
        ]
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn gc_refuses_to_update_pending_head_receipts_until_gc_syncs() {
    use crate::gc::{garbage_collect, GcRequest};
    use checkpoint_fs::directory_sync_test::observe;

    let root = store("recovery-parent-sync");
    let authority = PlatformRootedDir::open(&root).unwrap();
    let reader = StoreReader::from_authority(&root, &authority).unwrap();
    let planned = plan(&authority, &reader, 8, 30, now()).unwrap();
    authority.ensure_dir_all("gc/old-run").unwrap();
    let rel = "gc/old-run/heads.jsonl";
    write_rows(
        &authority,
        rel,
        &[decision_row("old-run", &planned, 0, &planned.close[0])],
    )
    .unwrap();
    std::fs::remove_file(root.join("heads/pre-main-00.json")).unwrap();
    let receipt = root.join(rel);
    let before = std::fs::read(&receipt).unwrap();

    let gc_id = PlatformRootedDir::open(&root.join("gc"))
        .unwrap()
        .identity();
    let hook = observe(move |dir| {
        if dir == gc_id {
            return Err(std::io::Error::from_raw_os_error(5)); // EIO
        }
        Ok(())
    });
    let collect = || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
            project_id: None,
        })
    };
    assert_eq!(collect().unwrap_err().code, "EIO");
    assert_eq!(std::fs::read(&receipt).unwrap(), before);
    drop(hook);

    collect().unwrap();
    let after = std::fs::read_to_string(receipt).unwrap();
    assert!(after.as_bytes().starts_with(&before));
    assert!(after.contains("removed-by-interrupted-run"));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_filename_aliases_its_head_only_where_a_fold_reaches_it() {
    assert!(filename_aliases("pre-rescue", "PRE-RESCUE.json"));
    assert!(filename_aliases("feature/x", "feature%2fx.json"));
    // Non-ASCII filenames that casefold onto an ASCII head filename.
    assert!(filename_aliases("pre-k", "pre-\u{212A}.json"));
    assert!(filename_aliases("pre-rescue", "pre-re\u{17F}cue.json"));
    assert!(!filename_aliases("pre-rescue", "pre-rescue.json"));
    // STORE-FORMAT V10 drift is accepted except on macOS, where any
    // difference refuses.
    assert_eq!(
        filename_aliases("main", "backup.json"),
        cfg!(target_os = "macos")
    );
}
