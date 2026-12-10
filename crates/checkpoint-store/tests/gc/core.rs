use checkpoint_format::JsonValue;
use checkpoint_store::{garbage_collect, GcRequest};

use super::support::{add_orphans, fixture, with_clock};

fn durable_tree(root: &std::path::Path, rel: &str) -> Vec<(String, Vec<u8>)> {
    fn walk(base: &std::path::Path, dir: &std::path::Path, out: &mut Vec<(String, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                walk(base, &entry.path(), out);
            } else {
                out.push((
                    entry
                        .path()
                        .strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                    std::fs::read(entry.path()).unwrap(),
                ));
            }
        }
    }
    let base = root.join(rel);
    let mut rows = Vec::new();
    walk(&base, &base, &mut rows);
    rows.sort_by(|left, right| left.0.cmp(&right.0));
    rows
}

#[test]
fn report_is_read_only_and_carries_the_complete_plan_shape() {
    let root = fixture();
    let (record, blob) = add_orphans(&root);
    let before_record = std::fs::read(&record).unwrap();
    let before_blob = std::fs::read(&blob).unwrap();
    let outcome = with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: false,
            project_id: None,
        })
        .unwrap()
    });
    assert_eq!(
        outcome.payload.keys().collect::<Vec<_>>(),
        vec![
            "complete",
            "swept",
            "collectable",
            "collectable_bytes",
            "withheld_young",
            "withheld_young_bytes",
            "kept_bytes",
            "kept_objects",
            "missing_but_reachable",
            "roots",
            "records_walked",
            "grace_ms",
            "journal_horizon",
            "rescue_heads",
            "sweep",
            "consented",
        ]
    );
    assert_eq!(std::fs::read(record).unwrap(), before_record);
    assert_eq!(std::fs::read(blob).unwrap(), before_blob);
    assert!(!root.join("gc").exists());
    assert_eq!(
        &outcome.lines[..3],
        &[
            "PREVIEW: nothing was deleted. This shows what `ckpt gc --yes` would do.",
            "This collection would FREE 2 object(s), 26 bytes.",
            "Keeping 9 object(s), 3902 bytes, reachable from 4 root(s) across 2 checkpoint(s).",
        ]
    );
    assert_eq!(
        outcome.lines[outcome.lines.len() - 2..],
        [
            "Nothing was deleted: this was only a preview.",
            "Run `ckpt gc --yes` to free those 2 object(s), 26 bytes.",
        ]
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn grace_cutoff_is_strict_and_withheld_receipt_bytes_are_exact() {
    use std::fs::{File, FileTimes};
    use std::time::{Duration, UNIX_EPOCH};

    const NOW: u64 = 4_102_444_800_000;
    let root = fixture();
    let (record, blob) = add_orphans(&root);
    File::options()
        .write(true)
        .open(&record)
        .unwrap()
        .set_times(
            FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_millis(NOW - 3_600_000)),
        )
        .unwrap();
    File::options()
        .write(true)
        .open(&blob)
        .unwrap()
        .set_times(
            FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_millis(NOW - 3_599_000)),
        )
        .unwrap();
    let outcome = with_clock(&NOW.to_string(), || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
            project_id: None,
        })
        .unwrap()
    });
    assert!(!record.exists(), "exact grace boundary is collectable");
    assert!(blob.exists(), "strictly newer object is withheld");
    let collectable = outcome
        .payload
        .get("collectable")
        .unwrap()
        .as_array()
        .unwrap();
    let withheld = outcome
        .payload
        .get("withheld_young")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(collectable.len(), 1);
    assert_eq!(withheld.len(), 1);
    assert_eq!(
        withheld[0].as_object().unwrap().keys().collect::<Vec<_>>(),
        vec!["kind", "id", "bytes", "age_ms"]
    );
    let sweep = outcome.payload.get("sweep").unwrap().as_object().unwrap();
    let receipts = std::path::PathBuf::from(sweep.get("receipts").unwrap().as_str().unwrap());
    let rows: Vec<JsonValue> = std::fs::read_to_string(receipts)
        .unwrap()
        .lines()
        .map(|line| checkpoint_format::parse_plain_json(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[1]
            .as_object()
            .unwrap()
            .get("verdict")
            .and_then(JsonValue::as_str),
        Some("withheld")
    );
    assert_eq!(
        rows[1]
            .as_object()
            .unwrap()
            .get("reason")
            .and_then(JsonValue::as_str),
        Some("unreferenced but inside the grace window; a save in flight is indistinguishable from an abandoned one by reachability alone")
    );
    assert!(
        outcome
            .lines
            .iter()
            .any(|line| line
                .contains("WITHIN THE GRACE WINDOW (3600000ms) and will not be collected"))
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn disappearance_after_plan_is_reported_as_already_absent() {
    let root = fixture();
    let (record, blob) = add_orphans(&root);
    let signal = root.with_extension("absent-signal");
    let release = root.with_extension("absent-release");
    let outcome = with_clock("4102444800000", || {
        std::env::set_var("CHECKPOINT_PAUSE_SIGNAL", &signal);
        std::env::set_var("CHECKPOINT_PAUSE_RELEASE", &release);
        let child = super::authority::paused_gc(root.clone(), "gc:planned-before-receipts");
        super::authority::wait_for(&signal);
        std::fs::remove_file(&blob).unwrap();
        std::fs::write(&release, b"release\n").unwrap();
        let outcome = child.join().unwrap().unwrap();
        super::authority::clear_pause_env();
        outcome
    });
    assert!(!record.exists());
    let sweep = outcome.payload.get("sweep").unwrap().as_object().unwrap();
    let absent = sweep.get("already_absent").unwrap().as_array().unwrap();
    assert_eq!(absent.len(), 1);
    assert_eq!(
        absent[0].as_object().unwrap().keys().collect::<Vec<_>>(),
        vec!["kind", "id"]
    );
    assert_eq!(
        absent[0]
            .as_object()
            .unwrap()
            .get("kind")
            .and_then(JsonValue::as_str),
        Some("blob")
    );
    assert!(outcome
        .lines
        .iter()
        .any(|line| line.contains("were ALREADY GONE when the sweep reached them")));
    let run = sweep.get("run").unwrap().as_str().unwrap();
    let progress = std::fs::read_to_string(root.join("gc").join(run).join("swept.jsonl")).unwrap();
    assert!(progress.contains("\"present\":false"));
    let _ = std::fs::remove_file(signal);
    let _ = std::fs::remove_file(release);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn consent_writes_decisions_before_deleting_records_then_blobs() {
    let root = fixture();
    let (record, blob) = add_orphans(&root);
    let outcome = with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
            project_id: None,
        })
        .unwrap()
    });
    assert!(!record.exists());
    assert!(!blob.exists());
    let sweep = outcome.payload.get("sweep").unwrap().as_object().unwrap();
    assert!(sweep.get("swept_objects").unwrap().as_int().unwrap() >= 2);
    let receipts = std::path::PathBuf::from(sweep.get("receipts").unwrap().as_str().unwrap());
    let decisions = std::fs::read_to_string(receipts).unwrap();
    assert!(
        decisions.find("\"kind\":\"record\"").unwrap()
            < decisions.find("\"kind\":\"blob\"").unwrap()
    );
    let run_dir = root
        .join("gc")
        .join(sweep.get("run").unwrap().as_str().unwrap());
    assert!(run_dir.join("done.json").is_file());
    assert_eq!(
        std::fs::read_to_string(run_dir.join("swept.jsonl"))
            .unwrap()
            .lines()
            .count(),
        sweep.get("swept_objects").unwrap().as_int().unwrap() as usize
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn composed_roots_preserve_every_reachable_record_and_object_byte() {
    let root = fixture();
    let records_before = durable_tree(&root, "records");
    let objects_before = durable_tree(&root, "objects");
    let (orphan_record, orphan_blob) = add_orphans(&root);
    with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
            project_id: None,
        })
        .unwrap()
    });
    assert!(!orphan_record.exists());
    assert!(!orphan_blob.exists());
    assert_eq!(durable_tree(&root, "records"), records_before);
    assert_eq!(durable_tree(&root, "objects"), objects_before);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn missing_reachable_refuses_before_receipts_or_orphan_deletion() {
    let root = fixture();
    let missing = "0f444c7cdbb901b8230e958b9c72fd5074dc234a7dc320f82185bff3211be7d9";
    std::fs::remove_file(root.join("objects/0f").join(missing)).unwrap();
    let (orphan_record, orphan_blob) = add_orphans(&root);
    let error = with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
            project_id: None,
        })
        .unwrap_err()
    });
    assert_eq!(error.code, "gc/cannot-assess");
    assert_eq!(
        error.detail.get("reason").and_then(JsonValue::as_str),
        Some("object-unreadable")
    );
    assert!(orphan_record.exists());
    assert!(orphan_blob.exists());
    assert!(!root.join("gc").exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn ages_are_whole_non_negative_milliseconds() {
    use super::support::gc;
    use checkpoint_format::{parse_plain_json, JsonValue};
    const BASE: u64 = 4_102_444_800_000;
    use std::fs::{File, FileTimes};
    use std::time::{Duration, UNIX_EPOCH};

    let root = fixture();
    let (record, blob) = add_orphans(&root);
    // Fractional: 2h minus 0.6ms old at the clock.
    File::options()
        .write(true)
        .open(&record)
        .unwrap()
        .set_times(
            FileTimes::new()
                .set_modified(UNIX_EPOCH + Duration::from_micros((BASE - 7_200_000) * 1000 + 400)),
        )
        .unwrap();
    let outcome = gc(&root, false, &BASE.to_string());
    let age = outcome
        .payload
        .get("collectable")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row.as_object().unwrap())
        .find(|row| row.get("kind") == Some(&JsonValue::from("record")))
        .unwrap()
        .get("age_ms")
        .cloned();
    assert_eq!(
        age,
        Some(JsonValue::Int(7_199_999)),
        "floored, not fractional"
    );

    // Future-dated: the file is NEWER than the clock. Never negative.
    File::options()
        .write(true)
        .open(&blob)
        .unwrap()
        .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_millis(BASE + 5_000)))
        .unwrap();
    let outcome = gc(&root, true, &BASE.to_string());
    let withheld = outcome
        .payload
        .get("withheld_young")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(withheld.len(), 1);
    assert_eq!(
        withheld[0].as_object().unwrap().get("age_ms"),
        Some(&JsonValue::Int(0))
    );
    // The durable decision row carries the same clamped integer.
    let run: std::path::PathBuf = std::fs::read_dir(root.join("gc"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let decisions = std::fs::read_to_string(run.join("decisions.jsonl")).unwrap();
    for row in decisions.lines() {
        let row = parse_plain_json(row).unwrap().into_object().unwrap();
        let age = row.get("age_ms").unwrap();
        assert!(matches!(age, JsonValue::Int(n) if *n >= 0), "{age:?}");
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn gc_reclaims_stale_empty_lock_and_leaves_no_release_tmp() {
    use std::fs::{File, FileTimes};
    use std::time::{Duration, UNIX_EPOCH};

    let root = fixture();
    let (record, blob) = add_orphans(&root);
    let lock_path = root.join("lock.json");
    std::fs::write(&lock_path, b"").unwrap();

    // Fresh empty lock.json: refused without touching orphans or littering tmp/.
    let err = with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
            project_id: None,
        })
        .unwrap_err()
    });
    assert_eq!(err.code, "lock/held");
    assert_eq!(
        err.detail.get("reason"),
        Some(&JsonValue::from("unreadable-lock-fresh"))
    );
    assert!(record.exists() && blob.exists());

    // Backdate past the 10 s grace window: gc reclaims it, completes the sweep,
    // releases cleanly, and leaves no lock-release-*.tmp or lock-*.tmp behind.
    let old = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    File::options()
        .append(true)
        .open(&lock_path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(old))
        .unwrap();

    let outcome = with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
            project_id: None,
        })
        .unwrap()
    });
    assert!(!record.exists());
    assert!(!blob.exists());
    assert!(!lock_path.exists());
    assert!(outcome.payload.get("sweep").is_some());
    let tmp_leftovers: Vec<String> = std::fs::read_dir(root.join("tmp"))
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    assert!(
        tmp_leftovers.is_empty(),
        "expected no leftover tmp/ lock files after gc, found: {tmp_leftovers:?}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn gc_appends_swept_receipts_without_rewriting_and_heals_torn_tail_on_recovery() {
    use checkpoint_integrity::receipts::{
        explain_missing_object, StoreFs, GONE_OVERFLOWED, GONE_RETIRED,
    };

    // (1) Sweep >128 objects: swept.jsonl is appended via O_APPEND (O(1) run-dir
    // syncs, never rewritten per object) and readable by verify.
    let root = fixture();
    let count = 160usize;
    let mut ids = Vec::with_capacity(count);
    for i in 0..count {
        let bytes = format!("append-receipt-orphan-{i}\n").into_bytes();
        let hash = checkpoint_format::sha256_hex(&bytes);
        let dir = root.join("objects").join(&hash[..2]);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(&hash), bytes).unwrap();
        ids.push(hash);
    }

    #[cfg(target_os = "linux")]
    let run_dir_syncs = {
        use std::sync::{Arc, Mutex};
        let synced = Arc::new(Mutex::new(Vec::<checkpoint_fs::HandleIdentity>::new()));
        let synced_clone = Arc::clone(&synced);
        let outcome = with_clock("4102444800000", || {
            let _obs = checkpoint_fs::directory_sync_test::observe(move |id| {
                synced_clone.lock().unwrap().push(id);
                Ok(())
            });
            garbage_collect(GcRequest {
                root: root.clone(),
                consented: true,
                project_id: None,
            })
            .unwrap()
        });
        let run = outcome
            .payload
            .get("sweep")
            .unwrap()
            .as_object()
            .unwrap()
            .get("run")
            .and_then(JsonValue::as_str)
            .unwrap()
            .to_string();
        let run_dir = root.join("gc").join(&run);
        let run_id = checkpoint_fs::PlatformRootedDir::open(&run_dir)
            .unwrap()
            .identity();
        let dir_sync_count = synced
            .lock()
            .unwrap()
            .iter()
            .filter(|id| **id == run_id)
            .count();
        (outcome, run, dir_sync_count)
    };
    #[cfg(not(target_os = "linux"))]
    let run_dir_syncs = {
        let outcome = with_clock("4102444800000", || {
            garbage_collect(GcRequest {
                root: root.clone(),
                consented: true,
                project_id: None,
            })
            .unwrap()
        });
        let run = outcome
            .payload
            .get("sweep")
            .unwrap()
            .as_object()
            .unwrap()
            .get("run")
            .and_then(JsonValue::as_str)
            .unwrap()
            .to_string();
        (outcome, run, 0usize)
    };

    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
    let (outcome, run, dir_sync_count) = run_dir_syncs;
    let sweep = outcome.payload.get("sweep").unwrap().as_object().unwrap();
    assert_eq!(
        sweep.get("swept_objects"),
        Some(&JsonValue::Int(count as i64))
    );
    #[cfg(target_os = "linux")]
    assert!(
        dir_sync_count <= 5,
        "sweeping {count} objects synced gc/{run} {dir_sync_count} times (expected O(1), not O(N))"
    );
    let run_dir = root.join("gc").join(&run);
    let swept_text = std::fs::read_to_string(run_dir.join("swept.jsonl")).unwrap();
    assert_eq!(swept_text.lines().count(), count);

    let fs = StoreFs::open(&root);
    for id in [&ids[0], &ids[count - 1]] {
        let gone = explain_missing_object(&fs, &root, "blob", id);
        assert_eq!(gone.state, GONE_RETIRED);
        assert_eq!(gone.run.as_deref(), Some(run.as_str()));
    }

    // (2) Pending run with a torn final line in swept.jsonl (from a crash
    // mid-O_APPEND) is healed by recovery and missing finished rows are written.
    let pending_dir = root.join("gc/gc-torn-pending");
    std::fs::create_dir_all(pending_dir.join("removals")).unwrap();
    let id1 = "1".repeat(64);
    let id2 = "2".repeat(64);
    std::fs::write(
        pending_dir.join("decisions.jsonl"),
        format!(
            "{{\"record_type\":\"checkpoint-gc-decision\",\"run\":\"gc-torn-pending\",\"kind\":\"blob\",\"id\":\"{id1}\",\"bytes\":10,\"verdict\":\"collectable\"}}\n\
             {{\"record_type\":\"checkpoint-gc-decision\",\"run\":\"gc-torn-pending\",\"kind\":\"blob\",\"id\":\"{id2}\",\"bytes\":20,\"verdict\":\"collectable\"}}\n"
        ),
    )
    .unwrap();
    std::fs::write(pending_dir.join(format!("removals/blob-{id1}")), b"").unwrap();
    std::fs::write(pending_dir.join(format!("removals/blob-{id2}")), b"").unwrap();
    let mut torn_swept = format!(
        "{{\"record_type\":\"checkpoint-gc-swept\",\"run\":\"gc-torn-pending\",\"kind\":\"blob\",\"id\":\"{id1}\",\"bytes\":10,\"present\":true,\"at\":\"2026-01-01T00:00:00.000Z\"}}\n\
         {{\"record_type\":\"checkpoint-gc-swept\",\"id\":\"{id2}\",\"trun"
    )
    .into_bytes();
    torn_swept.extend_from_slice(&[0xe2, 0x98]); // cut inside a UTF-8 char
    std::fs::write(pending_dir.join("swept.jsonl"), torn_swept).unwrap();

    with_clock("4102444810000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
            project_id: None,
        })
        .unwrap()
    });
    assert!(pending_dir.join("done.json").is_file());
    let healed = std::fs::read_to_string(pending_dir.join("swept.jsonl")).unwrap();
    assert_eq!(
        healed.lines().count(),
        2,
        "torn line replaced by complete row"
    );
    for line in healed.lines() {
        checkpoint_format::parse_plain_json(line).unwrap();
    }
    let fs = StoreFs::open(&root);
    for id in [&id1, &id2] {
        let gone = explain_missing_object(&fs, &root, "blob", id);
        assert_eq!(gone.state, GONE_RETIRED);
        assert_eq!(gone.run.as_deref(), Some("gc-torn-pending"));
    }

    // (3) An old closed run whose swept.jsonl has a torn final line is still
    // summarized and pruned into gc/receipt-overflow.jsonl by retention.
    let old_run = "gc-20000101-torn";
    let old_dir = root.join("gc").join(old_run);
    let id3 = "3".repeat(64);
    std::fs::create_dir_all(&old_dir).unwrap();
    std::fs::write(
        old_dir.join("done.json"),
        format!(
            "{{\"record_type\":\"checkpoint-gc-run\",\"run\":\"{old_run}\",\"finished_at\":\"2000-01-01T00:00:00.000Z\"}}\n"
        ),
    )
    .unwrap();
    std::fs::write(
        old_dir.join("swept.jsonl"),
        format!(
            "{{\"record_type\":\"checkpoint-gc-swept\",\"run\":\"{old_run}\",\"kind\":\"blob\",\"id\":\"{id3}\",\"bytes\":30,\"present\":true,\"at\":\"2000-01-01T00:00:00.000Z\"}}\n\
             {{\"record_type\":\"checkpoint-gc-swept\",\"id\":\"torn"
        ),
    )
    .unwrap();
    for step in 0..8 {
        with_clock(&(4_102_444_820_000u64 + step * 10_000).to_string(), || {
            garbage_collect(GcRequest {
                root: root.clone(),
                consented: true,
                project_id: None,
            })
            .unwrap()
        });
    }
    assert!(
        !old_dir.exists(),
        "closed run with torn final line must prune cleanly"
    );
    let fs = StoreFs::open(&root);
    let overflowed = explain_missing_object(&fs, &root, "blob", &id3);
    assert_eq!(overflowed.state, GONE_OVERFLOWED);
    assert_eq!(overflowed.run.as_deref(), Some(old_run));

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn gc_preserves_bytes_of_hard_linked_outside_copies() {
    use checkpoint_integrity::receipts::{explain_missing_object, StoreFs, GONE_RETIRED};
    let root = fixture();
    let (record, blob) = add_orphans(&root);
    let record_bytes = std::fs::read(&record).unwrap();
    let blob_bytes = std::fs::read(&blob).unwrap();
    let blob_id = blob.file_name().unwrap().to_string_lossy().into_owned();
    let record_id = record.file_stem().unwrap().to_string_lossy().into_owned();

    let outside = root.with_extension("hardlink-backup");
    std::fs::create_dir_all(&outside).unwrap();
    let outside_blob = outside.join("backup-blob");
    let outside_record = outside.join("backup-record.json");
    std::fs::hard_link(&blob, &outside_blob).unwrap();
    std::fs::hard_link(&record, &outside_record).unwrap();

    let outcome = with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
            project_id: None,
        })
        .unwrap()
    });
    let sweep = outcome.payload.get("sweep").unwrap().as_object().unwrap();
    assert_eq!(sweep.get("swept_objects"), Some(&JsonValue::Int(2)));

    assert!(!blob.exists(), "collected loose blob removed from store");
    assert!(!record.exists(), "collected record removed from store");
    assert_eq!(
        std::fs::read(&outside_blob).unwrap(),
        blob_bytes,
        "hard-linked outside copy of collected blob must keep its bytes"
    );
    assert_eq!(
        std::fs::read(&outside_record).unwrap(),
        record_bytes,
        "hard-linked outside copy of collected record must keep its bytes"
    );

    let fs = StoreFs::open(&root);
    assert_eq!(
        explain_missing_object(&fs, &root, "blob", &blob_id).state,
        GONE_RETIRED
    );
    assert_eq!(
        explain_missing_object(&fs, &root, "record", &record_id).state,
        GONE_RETIRED
    );

    std::fs::remove_dir_all(outside).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn hard_link_created_at_staged_path_just_before_swap_keeps_its_bytes() {
    use checkpoint_integrity::receipts::{explain_missing_object, StoreFs, GONE_RETIRED};

    let root = fixture();
    let (record, blob) = add_orphans(&root);
    let record_bytes = std::fs::read(&record).unwrap();
    let blob_bytes = std::fs::read(&blob).unwrap();
    let record_id = record.file_stem().unwrap().to_string_lossy().into_owned();
    let blob_id = blob.file_name().unwrap().to_string_lossy().into_owned();
    let outside = root.with_extension("staged-hardlink-backup");
    std::fs::create_dir_all(&outside).unwrap();
    let backup_staged = outside.join("captured-mid-gc");
    let signal = root.with_extension("swap-signal");
    let release = root.with_extension("swap-release");

    let (expected_bytes, outcome) = with_clock("4102444800000", || {
        std::env::set_var("CHECKPOINT_PAUSE_SIGNAL", &signal);
        std::env::set_var("CHECKPOINT_PAUSE_RELEASE", &release);
        let child = super::authority::paused_gc(root.clone(), "gc:transition-staged-before-unlink");
        super::authority::wait_for(&signal);
        // Locate the staged file inside gc/<run>/removals/ and hard-link it
        // right before finish_staged_removal swaps the 0-byte marker over it.
        let run_dir = std::fs::read_dir(root.join("gc"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.is_dir())
            .expect("gc run dir");
        let staged_entry = std::fs::read_dir(run_dir.join("removals"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .next()
            .expect("staged transition file");
        let expected_bytes = if staged_entry
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("record-")
        {
            record_bytes.clone()
        } else {
            blob_bytes.clone()
        };
        std::fs::hard_link(&staged_entry, &backup_staged).unwrap();
        std::fs::write(&release, b"release\n").unwrap();
        let outcome = child.join().unwrap().unwrap();
        super::authority::clear_pause_env();
        (expected_bytes, outcome)
    });

    let sweep = outcome.payload.get("sweep").unwrap().as_object().unwrap();
    assert_eq!(sweep.get("swept_objects"), Some(&JsonValue::Int(2)));
    assert!(!record.exists());
    assert!(!blob.exists());
    assert_eq!(
        std::fs::read(&backup_staged).unwrap(),
        expected_bytes,
        "a hard link created at the staged path just before the marker swap must keep its bytes"
    );
    let fs = StoreFs::open(&root);
    assert_eq!(
        explain_missing_object(&fs, &root, "record", &record_id).state,
        GONE_RETIRED
    );
    assert_eq!(
        explain_missing_object(&fs, &root, "blob", &blob_id).state,
        GONE_RETIRED
    );
    let _ = std::fs::remove_file(signal);
    let _ = std::fs::remove_file(release);
    std::fs::remove_dir_all(outside).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn substitute_at_staged_path_between_check_and_swap_survives_and_gc_refuses() {
    let root = fixture();
    let (_record, _blob) = add_orphans(&root);
    let signal = root.with_extension("sub-signal");
    let release = root.with_extension("sub-release");
    let aside = root.with_extension("sub-aside");
    let substitute_bytes = b"only copy of substitute file - must survive";

    let (staged_path, substitute_id, err) = with_clock("4102444800000", || {
        std::env::set_var("CHECKPOINT_PAUSE_SIGNAL", &signal);
        std::env::set_var("CHECKPOINT_PAUSE_RELEASE", &release);
        let child = super::authority::paused_gc(root.clone(), "fs:removal-before-marker-swap");
        super::authority::wait_for(&signal);

        // Locate the staged file inside gc/<run>/removals/ (ignoring the
        // marker-*.tmp that finish_staged_removal just synced).
        let run_dir = std::fs::read_dir(root.join("gc"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.is_dir())
            .expect("gc run dir");
        let staged_entry = std::fs::read_dir(run_dir.join("removals"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                let name = p.file_name().unwrap().to_string_lossy();
                !checkpoint_fs::is_removal_marker_name(&name)
            })
            .expect("staged transition file");

        // Move the witnessed inode aside and plant a different file whose only
        // copy is at the staged path — after finish_staged_removal already
        // checked same_file and created the 0-byte marker.
        std::fs::rename(&staged_entry, &aside).unwrap();
        std::fs::write(&staged_entry, substitute_bytes).unwrap();
        let substitute_id =
            checkpoint_fs::file_id(&std::fs::File::open(&staged_entry).unwrap()).unwrap();

        std::fs::write(&release, b"release\n").unwrap();
        let err = child
            .join()
            .unwrap()
            .expect_err("GC must refuse when the staged name was substituted before swap");
        super::authority::clear_pause_env();
        (staged_entry, substitute_id, err)
    });

    assert_eq!(err.code, "fs/file-identity-changed", "{err}");
    assert_eq!(
        std::fs::read(&staged_path).unwrap(),
        substitute_bytes,
        "substituted file must keep its bytes intact"
    );
    assert_eq!(
        checkpoint_fs::file_id(&std::fs::File::open(&staged_path).unwrap()).unwrap(),
        substitute_id,
        "substituted file must remain the exact same inode"
    );
    let leftover_markers: Vec<_> = std::fs::read_dir(staged_path.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|e| checkpoint_fs::is_removal_marker_name(&e.file_name().to_string_lossy()))
        .collect();
    assert!(
        leftover_markers.is_empty(),
        "marker temp file should be cleaned up on refusal"
    );
    let _ = std::fs::remove_file(aside);
    let _ = std::fs::remove_file(signal);
    let _ = std::fs::remove_file(release);
    std::fs::remove_dir_all(root).unwrap();
}
