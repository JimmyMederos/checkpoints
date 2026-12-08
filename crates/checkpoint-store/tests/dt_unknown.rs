//! Store-reading and store-maintenance paths (GC inventory, pending recovery,
//! receipt retention, stale tmp sweep, and loose-to-pack repack) under
//! filesystems whose directory listings report `DT_UNKNOWN`
//! (`EntryKind::Unknown`).

#[allow(dead_code)]
#[path = "gc/support.rs"]
mod support;

use std::path::Path;

use checkpoint_cas::pack::encode_pack;
use checkpoint_cas::BlobReader;
use checkpoint_format::{layout, sha256_hex, ContentHash, JsonValue};
use checkpoint_fs::dt_unknown_test::force_unknown_entries;
use checkpoint_store::{garbage_collect, upgrade_store, GcRequest, UpgradeRequest};

const NOW: &str = "4102444800000";

fn gc(root: &Path, consented: bool) -> checkpoint_store::GcOutcome {
    support::with_clock(NOW, || {
        garbage_collect(GcRequest {
            root: root.to_path_buf(),
            consented,
            project_id: None,
        })
        .unwrap()
    })
}

fn collectable_ids(outcome: &checkpoint_store::GcOutcome) -> Vec<String> {
    let JsonValue::Array(rows) = outcome.payload.get("collectable").unwrap() else {
        panic!("collectable is an array");
    };
    let mut ids: Vec<String> = rows
        .iter()
        .map(|row| {
            row.as_object()
                .unwrap()
                .get("id")
                .and_then(JsonValue::as_str)
                .unwrap()
                .to_string()
        })
        .collect();
    ids.sort();
    ids
}

#[test]
fn gc_plan_and_sweep_work_under_dt_unknown() {
    let root = support::fixture();
    let (orphan_record, orphan_blob) = support::add_orphans(&root);
    let packed_orphan = b"packed orphan under dt_unknown\n";
    let (pack_bytes, pack_name) = encode_pack(&[(packed_orphan.as_slice(), 1_000)]);
    std::fs::create_dir_all(root.join("objects/pack")).unwrap();
    std::fs::write(
        root.join(format!("objects/pack/{pack_name}.pack")),
        pack_bytes,
    )
    .unwrap();

    let _unknown = force_unknown_entries();

    let preview = gc(&root, false);
    let mut expected = vec![
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
        sha256_hex(packed_orphan),
    ];
    expected.sort();
    assert_eq!(collectable_ids(&preview), expected);

    let swept = gc(&root, true);
    assert_eq!(collectable_ids(&swept), expected);
    assert!(!orphan_record.exists());
    assert!(!orphan_blob.exists());
    assert!(!BlobReader::new(&layout(&root))
        .has(&ContentHash::new(sha256_hex(packed_orphan)).unwrap())
        .unwrap());

    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn gc_pending_recovery_works_under_dt_unknown() {
    let root = support::fixture();
    // Move one reachable fixture blob out of objects/ and into a pending run's
    // removals/ directory to simulate a crash mid-sweep.
    let canonical = std::fs::read_dir(root.join("objects"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name() != "pack")
        .flat_map(|shard| std::fs::read_dir(shard.path()).unwrap())
        .next()
        .unwrap()
        .unwrap()
        .path();
    let blob_hash = canonical
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let blob_bytes = std::fs::read(&canonical).unwrap();
    std::fs::remove_file(&canonical).unwrap();
    assert!(!canonical.exists());

    // Simulate an interrupted GC run: decisions.jsonl + stranded removal file,
    // no done.json.
    let run_dir = root.join("gc/gc-20260101000000000-deadbeef");
    std::fs::create_dir_all(run_dir.join("removals")).unwrap();
    std::fs::write(
        run_dir.join("decisions.jsonl"),
        format!(
            "{{\"kind\":\"blob\",\"id\":\"{blob_hash}\",\"verdict\":\"collectable\",\"bytes\":{}}}\n",
            blob_bytes.len()
        ),
    )
    .unwrap();
    std::fs::write(
        run_dir.join("removals").join(format!("blob-{blob_hash}")),
        &blob_bytes,
    )
    .unwrap();

    // Also place a regular file beside the run dir (receipt-overflow.jsonl) so
    // pending_runs must distinguish files from directories under DT_UNKNOWN.
    std::fs::write(root.join("gc/receipt-overflow.jsonl"), b"").unwrap();

    let _unknown = force_unknown_entries();
    // Sweep under DT_UNKNOWN: must discover the pending run, restore its
    // stranded transition back to canonical objects/, keep it (since it is
    // reachable), and close the interrupted run with done.json.
    let _ = gc(&root, true);
    assert!(
        canonical.exists(),
        "stranded reachable blob must be restored under DT_UNKNOWN"
    );
    assert_eq!(std::fs::read(&canonical).unwrap(), blob_bytes);
    assert!(
        run_dir.join("done.json").exists(),
        "pending run must be discovered and closed under DT_UNKNOWN"
    );

    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn gc_receipt_prune_works_under_dt_unknown() {
    let root = support::fixture();
    // Seed 9 finished GC runs (limit is 8), plus a fresh run from gc() => 10 total,
    // so 2 oldest runs must be pruned and summarized into receipt-overflow.jsonl.
    for i in 0..9 {
        let run = format!("gc-2026010100000{i}000-0000000{i}");
        let dir = root.join("gc").join(&run);
        std::fs::create_dir_all(dir.join("removals")).unwrap();
        let fake_hash = format!("{i:064x}");
        std::fs::write(
            dir.join("swept.jsonl"),
            format!("{{\"kind\":\"blob\",\"id\":\"{fake_hash}\",\"present\":true,\"bytes\":12}}\n"),
        )
        .unwrap();
        std::fs::write(dir.join("removals").join(format!("blob-{fake_hash}")), b"").unwrap();
        std::fs::write(
            dir.join("done.json"),
            format!(
                "{{\"record_type\":\"checkpoint-gc-run\",\"run\":\"{run}\",\"finished_at\":\"2026-01-01T00:00:0{i}.000Z\"}}\n"
            ),
        )
        .unwrap();
    }

    let _unknown = force_unknown_entries();
    let outcome = gc(&root, true);
    let retention = outcome
        .payload
        .get("sweep")
        .and_then(JsonValue::as_object)
        .and_then(|s| s.get("receipt_retention"))
        .and_then(JsonValue::as_object)
        .unwrap();
    let pruned = retention
        .get("pruned")
        .and_then(JsonValue::as_array)
        .unwrap();
    assert_eq!(pruned.len(), 2, "expected 2 pruned runs: {retention:?}");
    assert!(root.join("gc/receipt-overflow.jsonl").exists());

    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn gc_receipt_prune_records_metadata_failure_as_skipped_without_failing_sweep() {
    use checkpoint_fs::dt_unknown_test::on_metadata;

    // Part 1: metadata failure on an old run directory during survey skips
    // that run without failing the completed sweep, and still prunes healthy
    // overflow runs.
    {
        let root = support::fixture();
        let (orphan_record, orphan_blob) = support::add_orphans(&root);
        for i in 0..10 {
            let run = format!("gc-2026010100000{i}000-0000000{i}");
            let dir = root.join("gc").join(&run);
            std::fs::create_dir_all(dir.join("removals")).unwrap();
            let fake_hash = format!("{i:064x}");
            std::fs::write(
                dir.join("swept.jsonl"),
                format!(
                    "{{\"kind\":\"blob\",\"id\":\"{fake_hash}\",\"present\":true,\"bytes\":12}}\n"
                ),
            )
            .unwrap();
            std::fs::write(
                dir.join("done.json"),
                format!(
                    "{{\"record_type\":\"checkpoint-gc-run\",\"run\":\"{run}\",\"finished_at\":\"2026-01-01T00:00:{i:02}.000Z\"}}\n"
                ),
            )
            .unwrap();
        }
        std::fs::write(root.join("gc/receipt-overflow.jsonl"), b"").unwrap();
        let blocked_run = "gc-20260101000000000-00000000";
        let blocked_rel = format!("gc/{blocked_run}");

        let swept_marker = orphan_blob.clone();
        let _unknown = force_unknown_entries();
        let _meta = on_metadata(move |rel| {
            // Inject EACCES only once the sweep has removed the orphan blob,
            // so the pre-sweep scans (however many metadata calls they make)
            // see the run and the post-sweep prune::survey() lookup fails.
            if rel == blocked_rel && !swept_marker.exists() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected EACCES during prune survey",
                ));
            }
            Ok(())
        });

        let outcome = gc(&root, true);
        assert!(!orphan_record.exists(), "sweep must have run and succeeded");
        assert!(!orphan_blob.exists(), "sweep must have run and succeeded");
        assert!(
            root.join("gc").join(blocked_run).is_dir(),
            "unreadable run must stay untouched"
        );
        let retention = outcome
            .payload
            .get("sweep")
            .and_then(JsonValue::as_object)
            .and_then(|s| s.get("receipt_retention"))
            .and_then(JsonValue::as_object)
            .unwrap();
        let skipped = retention
            .get("skipped")
            .and_then(JsonValue::as_array)
            .unwrap();
        assert!(
            skipped.iter().any(|row| {
                let obj = row.as_object().unwrap();
                obj.get("run") == Some(&JsonValue::from(blocked_run))
                    && obj.get("reason") == Some(&JsonValue::from("unreadable-receipts"))
            }),
            "expected survey metadata error to be recorded as skipped: {retention:?}"
        );
        let pruned = retention
            .get("pruned")
            .and_then(JsonValue::as_array)
            .unwrap();
        assert_eq!(
            pruned.len(),
            2,
            "healthy overflow runs must still be pruned: {retention:?}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Part 2: metadata failure inside removal_plan on an overflow run's child
    // records that run as skipped (untouched, unledgered) without failing gc,
    // while pruning healthy sibling overflow runs.
    {
        let root = support::fixture();
        for i in 0..9 {
            let run = format!("gc-2026010100000{i}000-0000000{i}");
            let dir = root.join("gc").join(&run);
            std::fs::create_dir_all(dir.join("removals")).unwrap();
            let fake_hash = format!("{i:064x}");
            std::fs::write(
                dir.join("swept.jsonl"),
                format!(
                    "{{\"kind\":\"blob\",\"id\":\"{fake_hash}\",\"present\":true,\"bytes\":12}}\n"
                ),
            )
            .unwrap();
            std::fs::write(dir.join("removals").join(format!("blob-{fake_hash}")), b"").unwrap();
            std::fs::write(
                dir.join("done.json"),
                format!(
                    "{{\"record_type\":\"checkpoint-gc-run\",\"run\":\"{run}\",\"finished_at\":\"2026-01-01T00:00:{i:02}.000Z\"}}\n"
                ),
            )
            .unwrap();
        }
        let blocked_run = "gc-20260101000000000-00000000";
        let blocked_child = format!("gc/{blocked_run}/removals/blob-{:064x}", 0);

        let _unknown = force_unknown_entries();
        let _meta = on_metadata(move |rel| {
            if rel == blocked_child {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected EACCES during removal_plan",
                ));
            }
            Ok(())
        });

        let outcome = gc(&root, true);
        assert!(
            root.join("gc").join(blocked_run).is_dir(),
            "run whose removal_plan failed must stay intact"
        );
        let retention = outcome
            .payload
            .get("sweep")
            .and_then(JsonValue::as_object)
            .and_then(|s| s.get("receipt_retention"))
            .and_then(JsonValue::as_object)
            .unwrap();
        let skipped = retention
            .get("skipped")
            .and_then(JsonValue::as_array)
            .unwrap();
        assert!(
            skipped.iter().any(|row| {
                let obj = row.as_object().unwrap();
                obj.get("run") == Some(&JsonValue::from(blocked_run))
                    && obj.get("reason") == Some(&JsonValue::from("unreadable-receipts"))
            }),
            "expected removal_plan metadata error to be recorded as skipped: {retention:?}"
        );
        let pruned = retention
            .get("pruned")
            .and_then(JsonValue::as_array)
            .unwrap();
        assert_eq!(
            pruned,
            &vec![JsonValue::from("gc-20260101000001000-00000001")],
            "healthy sibling overflow run must still be pruned: {retention:?}"
        );
        let ledger_text = std::fs::read_to_string(root.join("gc/receipt-overflow.jsonl")).unwrap();
        assert!(
            !ledger_text.contains(blocked_run),
            "skipped run must not be ledgered"
        );
        assert!(
            ledger_text.contains("gc-20260101000001000-00000001"),
            "pruned sibling run must be ledgered"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[test]
fn gc_tmp_sweep_works_under_dt_unknown() {
    let root = support::fixture();
    let tmp = root.join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let stale_file = tmp.join("pack-1a2b-0123456789abcdef.tmp");
    std::fs::write(&stale_file, b"leftover pack staging bytes").unwrap();
    // A directory disguised with a staging name must be ignored, not removed.
    let decoy_dir = tmp.join("pack-1a2b-fedcba9876543210.tmp");
    std::fs::create_dir(&decoy_dir).unwrap();

    let _unknown = force_unknown_entries();
    let outcome = gc(&root, true);
    assert!(
        !stale_file.exists(),
        "stale staging file must be swept under DT_UNKNOWN"
    );
    assert!(
        decoy_dir.exists(),
        "directory named like a staging file must not be removed"
    );
    let tmp_cleanup = outcome
        .payload
        .get("tmp_cleanup")
        .and_then(JsonValue::as_object)
        .expect("tmp_cleanup present");
    let files = tmp_cleanup
        .get("files")
        .and_then(JsonValue::as_array)
        .unwrap();
    assert_eq!(files.len(), 1);

    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn repack_loose_works_under_dt_unknown() {
    let root = support::fixture();
    std::fs::create_dir_all(root.join("objects/pack")).unwrap();

    let _unknown = force_unknown_entries();

    let dry = upgrade_store(&UpgradeRequest {
        root: root.clone(),
        repack: true,
        dry_run: true,
    })
    .unwrap();
    assert!(dry.objects.small > 0, "fixture has small loose objects");
    assert!(
        dry.objects.unrecognised.is_empty(),
        "objects/pack and shards must not be unrecognised under DT_UNKNOWN: {:?}",
        dry.objects.unrecognised
    );

    let real = upgrade_store(&UpgradeRequest {
        root: root.clone(),
        repack: true,
        dry_run: false,
    })
    .unwrap();
    assert_eq!(real.objects.repacked, dry.objects.small);
    assert_eq!(real.objects.removed, dry.objects.small);
    assert!(real.objects.unrecognised.is_empty());
    assert!(!real.objects.packs.is_empty());

    std::fs::remove_dir_all(&root).unwrap();
}
