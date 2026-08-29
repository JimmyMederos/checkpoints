use checkpoint_store::{garbage_collect, GcRequest};

use super::support::{add_orphans, fixture, with_clock};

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
            "sweep",
            "consented",
        ]
    );
    assert_eq!(std::fs::read(record).unwrap(), before_record);
    assert_eq!(std::fs::read(blob).unwrap(), before_blob);
    assert!(!root.join("gc").exists());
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
