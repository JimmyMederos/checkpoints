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
