use super::support::{
    drop_every_live_root, field, findings, first_blob, fixture_copy, manifest_blob, state_of,
    tip_and_parent,
};
use checkpoint_format::JsonValue;
use checkpoint_history::store::StoreReader;
use checkpoint_integrity::verify::{
    verify_store, VERIFY_CANNOT_TELL, VERIFY_DAMAGED, VERIFY_INTACT,
};
use std::path::Path;

#[test]
fn quarantined_bytes_are_named_not_a_mystery() {
    let store_copy = fixture_copy("single-files", "quar");
    let (hash, blob) = first_blob(&store_copy);
    std::fs::remove_file(&blob).expect("remove blob");
    let quarantine = store_copy.join("quarantine");
    std::fs::create_dir_all(&quarantine).expect("quarantine dir");
    std::fs::write(quarantine.join(format!("{hash}.deadbeef.bin")), b"corrupt").expect("seed");

    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
    assert_eq!(state_of(&verdict), VERIFY_DAMAGED);
    let rows = findings(&verdict);
    let row = rows
        .iter()
        .find(|row| field(row, "q").and_then(JsonValue::as_str) == Some("object-present"))
        .expect("object-present row");
    assert_eq!(
        field(row, "gone").and_then(JsonValue::as_str),
        Some("quarantined")
    );
    let detail = field(row, "detail")
        .and_then(JsonValue::as_str)
        .expect("detail");
    assert!(
        detail.contains("CORRUPT and moved them to"),
        "the sentence names the evidence file: {detail}"
    );
    assert!(
        detail.contains(&format!("{hash}.deadbeef.bin")),
        "the sentence names the file: {detail}"
    );
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

/// The receipts of `sweep_receipts_make_a_missing_object_retired_not_damage`,
/// but the head still reaches the object: it is DAMAGED, whatever any receipt
/// says, and the sweep's explanation stays in the detail.
#[test]
fn a_live_record_outranks_the_receipts() {
    let store_copy = fixture_copy("single-files", "live-outranks");
    let (hash, blob) = first_blob(&store_copy);
    std::fs::remove_file(&blob).expect("remove blob");
    let run = store_copy.join("gc").join("2026-01-30T00-00-00-000Z");
    std::fs::create_dir_all(&run).expect("run dir");
    std::fs::write(
        run.join("swept.jsonl"),
        format!("{{\"kind\":\"blob\",\"id\":\"{hash}\",\"present\":true,\"at\":\"2026-01-30T00:00:00.000Z\"}}\n"),
    )
    .expect("swept");
    std::fs::write(
        run.join("decisions.jsonl"),
        format!(
            "{{\"kind\":\"blob\",\"id\":\"{hash}\",\"verdict\":\"collectable\",\"reason\":\"beyond the 90-day horizon\"}}\n"
        ),
    )
    .expect("decisions");

    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
    assert_eq!(state_of(&verdict), VERIFY_DAMAGED);
    assert_eq!(
        field(&verdict, "counts")
            .and_then(|c| field(c, "retired"))
            .and_then(JsonValue::as_int),
        Some(0)
    );
    let rows = findings(&verdict);
    let row = rows
        .iter()
        .find(|row| field(row, "q").and_then(JsonValue::as_str) == Some("object-present"))
        .expect("object-present row");
    let detail = field(row, "detail")
        .and_then(JsonValue::as_str)
        .expect("detail");
    assert!(detail.contains("COLLECTED it"), "{detail}");
    assert!(detail.contains("still reaches it"), "{detail}");
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

/// Receipts that say a sweep took `kind:id`, exactly as a real one writes them.
fn forge_receipts(store_root: &Path, kind: &str, id: &str) {
    let run = store_root.join("gc").join("2026-01-30T00-00-00-000Z");
    std::fs::create_dir_all(&run).expect("run dir");
    std::fs::write(
        run.join("swept.jsonl"),
        format!("{{\"kind\":\"{kind}\",\"id\":\"{id}\",\"present\":true,\"at\":\"2026-01-30T00:00:00.000Z\"}}\n"),
    )
    .expect("swept");
    std::fs::write(
        run.join("decisions.jsonl"),
        format!(
            "{{\"kind\":\"{kind}\",\"id\":\"{id}\",\"verdict\":\"collectable\",\"reason\":\"beyond the 90-day horizon\"}}\n"
        ),
    )
    .expect("decisions");
}

/// Every record whose `parents` name `parent`.
fn children_of(store_root: &Path, parent: &str) -> Vec<String> {
    let mut children = Vec::new();
    for shard in std::fs::read_dir(store_root.join("records")).expect("records") {
        for file in std::fs::read_dir(shard.expect("shard").path()).expect("shard dir") {
            let path = file.expect("record").path();
            let text = std::fs::read_to_string(&path).expect("record text");
            let record = checkpoint_format::parse_json(&text).expect("record json");
            let names_it = field(&record, "parents")
                .and_then(JsonValue::as_array)
                .is_some_and(|parents| parents.iter().any(|p| p.as_str() == Some(parent)));
            if names_it {
                let stem = path
                    .file_stem()
                    .expect("stem")
                    .to_string_lossy()
                    .into_owned();
                children.push(stem);
            }
        }
    }
    assert!(
        !children.is_empty(),
        "the fixture has a record under {parent}"
    );
    children
}

fn assert_damaged_naming_the_referrer(verdict: &JsonValue, referrers: &[String]) {
    assert_eq!(
        state_of(verdict),
        VERIFY_DAMAGED,
        "{}",
        checkpoint_format::stringify_json(verdict).unwrap_or_default()
    );
    let counts = field(verdict, "counts").expect("counts");
    assert_eq!(
        field(counts, "retired").and_then(JsonValue::as_int),
        Some(0),
        "nothing live may be retired"
    );
    let damaged = findings(verdict)
        .iter()
        .filter_map(|row| field(row, "detail").and_then(JsonValue::as_str))
        .find(|detail| detail.contains("still reaches it"))
        .expect("a finding says a live record still reaches it");
    assert!(
        referrers
            .iter()
            .any(|referrer| damaged.contains(&format!("named by {referrer}"))),
        "the finding names one of its referrers {referrers:?}: {damaged}"
    );
}

/// A record a live head reaches is gone and a receipt says the sweep took it:
/// DAMAGED (not cannot-tell, which is what a walk that gives up at the hole
/// used to produce), naming the record that still refers to it.
#[test]
fn a_missing_record_a_live_head_reaches_is_damaged_naming_its_referrer() {
    let store_copy = fixture_copy("diff-and-fork", "missing-record");
    let (_tip, parent) = tip_and_parent(&store_copy);
    let children = children_of(&store_copy, &parent);
    std::fs::remove_file(
        store_copy
            .join("records")
            .join(&parent[..2])
            .join(format!("{parent}.json")),
    )
    .expect("remove parent record");
    forge_receipts(&store_copy, "record", &parent);

    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
    assert_damaged_naming_the_referrer(&verdict, &children);
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

/// The same for a lane manifest: the record names it, the head reaches the
/// record, the blob is gone.
#[test]
fn a_missing_lane_manifest_a_live_head_reaches_is_damaged_naming_its_referrer() {
    let store_copy = fixture_copy("single-files", "missing-manifest");
    let (manifest_hash, manifest_path) = manifest_blob(&store_copy);
    std::fs::remove_file(&manifest_path).expect("remove manifest");
    forge_receipts(&store_copy, "blob", &manifest_hash);
    let tip = {
        let head =
            std::fs::read_to_string(store_copy.join("heads").join("main.json")).expect("head");
        let head = checkpoint_format::parse_json(&head).expect("head json");
        field(&head, "checkpoint_id")
            .and_then(JsonValue::as_str)
            .expect("tip")
            .to_string()
    };

    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
    assert_damaged_naming_the_referrer(&verdict, &[tip]);
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

/// With no live root, the same hole is retention: nothing needs the record.
#[test]
fn a_missing_record_nothing_live_reaches_is_still_retired() {
    let store_copy = fixture_copy("diff-and-fork", "retired-record");
    let (_tip, parent) = tip_and_parent(&store_copy);
    std::fs::remove_file(
        store_copy
            .join("records")
            .join(&parent[..2])
            .join(format!("{parent}.json")),
    )
    .expect("remove parent record");
    forge_receipts(&store_copy, "record", &parent);
    drop_every_live_root(&store_copy);

    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
    let counts = field(&verdict, "counts").expect("counts");
    // One finding per child that names the missing parent.
    assert!(
        field(counts, "retired").and_then(JsonValue::as_int) >= Some(1),
        "{}",
        checkpoint_format::stringify_json(&verdict).unwrap_or_default()
    );
    assert_eq!(state_of(&verdict), VERIFY_INTACT);
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

#[test]
fn sweep_receipts_make_a_missing_object_retired_not_damage() {
    let store_copy = fixture_copy("single-files", "retired");
    let (hash, blob) = first_blob(&store_copy);
    std::fs::remove_file(&blob).expect("remove blob");
    drop_every_live_root(&store_copy);
    let run = store_copy.join("gc").join("2026-01-30T00-00-00-000Z");
    std::fs::create_dir_all(&run).expect("run dir");
    std::fs::write(
        run.join("swept.jsonl"),
        format!("{{\"kind\":\"blob\",\"id\":\"{hash}\",\"present\":true,\"at\":\"2026-01-30T00:00:00.000Z\"}}\n"),
    )
    .expect("swept");
    std::fs::write(
        run.join("decisions.jsonl"),
        format!(
            "{{\"kind\":\"blob\",\"id\":\"{hash}\",\"verdict\":\"collectable\",\"reason\":\"beyond the 90-day horizon\"}}\n"
        ),
    )
    .expect("decisions");

    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
    // Retired is NOT damage and never degrades the store verdict.
    assert_eq!(state_of(&verdict), VERIFY_INTACT);
    assert_eq!(
        field(&verdict, "counts")
            .and_then(|c| field(c, "retired"))
            .and_then(JsonValue::as_int),
        Some(1)
    );
    let rows = findings(&verdict);
    let row = rows
        .iter()
        .find(|row| field(row, "q").and_then(JsonValue::as_str) == Some("object-present"))
        .expect("object-present row");
    assert_eq!(
        field(row, "gone").and_then(JsonValue::as_str),
        Some("retired")
    );
    let detail = field(row, "detail")
        .and_then(JsonValue::as_str)
        .expect("detail");
    assert!(
        detail.starts_with(
            "Sweep run 2026-01-30T00-00-00-000Z on 2026-01-30 COLLECTED it (beyond the 90-day horizon):"
        ),
        "{detail}"
    );
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

#[test]
fn a_plan_without_a_swept_row_is_not_retirement() {
    let store_copy = fixture_copy("single-files", "planned");
    let (hash, blob) = first_blob(&store_copy);
    std::fs::remove_file(&blob).expect("remove blob");
    let run = store_copy.join("gc").join("r1");
    std::fs::create_dir_all(&run).expect("run dir");
    std::fs::write(
        run.join("decisions.jsonl"),
        format!(
            "{{\"kind\":\"blob\",\"id\":\"{hash}\",\"bytes\":9007199254740992,\"age_ms\":1.25,\"verdict\":\"collectable\"}}\n"
        ),
    )
    .expect("decisions");

    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
    assert_eq!(state_of(&verdict), VERIFY_DAMAGED);
    let rows = findings(&verdict);
    let row = rows
        .iter()
        .find(|row| field(row, "q").and_then(JsonValue::as_str) == Some("object-present"))
        .expect("object-present row");
    assert_eq!(
        field(row, "gone").and_then(JsonValue::as_str),
        Some("planned")
    );
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

#[test]
fn a_torn_interior_receipt_line_means_the_receipts_cannot_be_read() {
    // regression (/V8 tear law, resolving ambiguity #54): a crash
    // can only tear the LAST line of an append-only file, so a torn
    // INTERIOR line means the receipt file was rewritten and no row in it
    // is the sweep's word. read_rows refuses `receipts/torn-interior`,
    // which surfaces as `receipts-unreadable` — classified CANNOT-TELL per
    // the three-state doctrine (an I/O condition is not a corruption
    // verdict), NOT damaged.
    let store_copy = fixture_copy("single-files", "torn-interior");
    let (hash, blob) = first_blob(&store_copy);
    std::fs::remove_file(&blob).expect("remove blob");
    let run = store_copy.join("gc").join("r1");
    std::fs::create_dir_all(&run).expect("run dir");
    std::fs::write(
        run.join("swept.jsonl"),
        format!("{{\"kind\":\"blob\",\"id\":\"{hash}\",\"present\":true}}\n"),
    )
    .expect("swept");
    // A torn INTERIOR line inside decisions.jsonl.
    std::fs::write(
        run.join("decisions.jsonl"),
        format!(
            "{{\"kind\":\"blob\",\"id\":\"{hash}\",\"verd\n{{\"kind\":\"blob\",\"id\":\"{hash}\",\"verdict\":\"collectable\",\"reason\":\"kept despite the tear\"}}\n"
        ),
    )
    .expect("decisions");

    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
    assert_eq!(state_of(&verdict), VERIFY_CANNOT_TELL);
    let rows = findings(&verdict);
    let row = rows
        .iter()
        .find(|row| field(row, "q").and_then(JsonValue::as_str) == Some("object-present"))
        .expect("object-present row");
    assert_eq!(
        field(row, "state").and_then(JsonValue::as_str),
        Some(VERIFY_CANNOT_TELL)
    );
    assert_eq!(
        field(row, "gone").and_then(JsonValue::as_str),
        Some("receipts-unreadable")
    );
    let detail = field(row, "detail")
        .and_then(JsonValue::as_str)
        .expect("detail");
    assert!(
        detail.contains("WHY IT IS GONE CANNOT BE DETERMINED"),
        "the honest sentence, not a retirement claim: {detail}"
    );
    assert!(
        detail.contains("receipts/torn-interior"),
        "the detail names the refusal: {detail}"
    );
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

#[test]
fn unreadable_receipts_are_cannot_tell_not_damage() {
    // regression, the I/O-error road in (the torn-interior road is
    // covered above): the gc/ directory itself cannot be READ, so no receipt
    // can account for the missing blob. Owner-ruled: receipts-unreadable is
    // CANNOT-TELL (exit-3 class) — an I/O condition is not a corruption
    // verdict.
    let store_copy = fixture_copy("single-files", "gc-eacces");
    let (_hash, blob) = first_blob(&store_copy);
    std::fs::remove_file(&blob).expect("remove blob");
    let gc = store_copy.join("gc");
    std::fs::create_dir_all(&gc).expect("gc dir");
    #[cfg_attr(windows, allow(unused_mut))] // the mode mutation is unix-only (review F6)
    let mut perms = std::fs::metadata(&gc).expect("meta").permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o000);
    }
    std::fs::set_permissions(&gc, perms).expect("chmod");
    // chmod-based denial is a no-op for euid 0 — a genuine environment
    // limit (not a missing fixture): prove the sabotage did not bite, say
    // so, and stop rather than passing vacuously.
    if std::fs::read_dir(&gc).is_ok() {
        eprintln!(
            "SKIP-LOUD: running with a uid that ignores file modes; cannot-tell row not exercised"
        );
        let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
        return;
    }

    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
    assert_eq!(state_of(&verdict), VERIFY_CANNOT_TELL);
    let rows = findings(&verdict);
    let row = rows
        .iter()
        .find(|row| field(row, "q").and_then(JsonValue::as_str) == Some("object-present"))
        .expect("object-present row");
    assert_eq!(
        field(row, "state").and_then(JsonValue::as_str),
        Some(VERIFY_CANNOT_TELL)
    );
    assert_eq!(
        field(row, "gone").and_then(JsonValue::as_str),
        Some("receipts-unreadable")
    );
    let detail = field(row, "detail")
        .and_then(JsonValue::as_str)
        .expect("detail");
    assert!(
        detail.contains("WHY IT IS GONE CANNOT BE DETERMINED"),
        "the honest sentence: {detail}"
    );
    // Restore permissions so the tempdir can be cleaned.
    #[cfg_attr(windows, allow(unused_mut))] // the mode mutation is unix-only (review F6)
    let mut perms = std::fs::metadata(&gc).expect("meta").permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o755);
    }
    std::fs::set_permissions(&gc, perms).expect("chmod back");
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

#[test]
fn a_torn_final_receipt_line_is_a_crash_artifact_and_tolerated() {
    // The other half of the tear law: a torn FINAL line is what a crash
    // actually leaves behind. It is tolerated — the intact rows before it
    // are still the sweep's word, so the retirement is honored.
    let store_copy = fixture_copy("single-files", "torn-tail");
    let (hash, blob) = first_blob(&store_copy);
    std::fs::remove_file(&blob).expect("remove blob");
    drop_every_live_root(&store_copy);
    let run = store_copy.join("gc").join("r1");
    std::fs::create_dir_all(&run).expect("run dir");
    std::fs::write(
        run.join("swept.jsonl"),
        format!("{{\"kind\":\"blob\",\"id\":\"{hash}\",\"present\":true}}\n"),
    )
    .expect("swept");
    // An intact decision row, then a torn FINAL line.
    std::fs::write(
        run.join("decisions.jsonl"),
        format!(
            "{{\"kind\":\"blob\",\"id\":\"{hash}\",\"verdict\":\"collectable\",\"reason\":\"kept despite the tear\"}}\n{{\"kind\":\"blob\",\"id\":\"{hash}\",\"verd"
        ),
    )
    .expect("decisions");

    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
    assert_eq!(
        state_of(&verdict),
        VERIFY_INTACT,
        "the tear must not hide the retirement"
    );
    let rows = findings(&verdict);
    let row = rows
        .iter()
        .find(|row| field(row, "q").and_then(JsonValue::as_str) == Some("object-present"))
        .expect("object-present row");
    assert_eq!(
        field(row, "gone").and_then(JsonValue::as_str),
        Some("retired")
    );
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

#[test]
fn verify_under_dt_unknown_honors_retired_receipts_and_turns_metadata_failure_into_cannot_tell() {
    let store_copy = fixture_copy("single-files", "dt-unknown-receipts");
    let (hash, blob) = first_blob(&store_copy);
    std::fs::remove_file(&blob).expect("remove blob");
    drop_every_live_root(&store_copy);
    forge_receipts(&store_copy, "blob", &hash);
    std::fs::write(store_copy.join("gc").join("receipt-overflow.jsonl"), b"").expect("overflow");

    let store = StoreReader::new(&store_copy);

    // Part 1: DT_UNKNOWN run directory still explains the retired object.
    {
        let _unknown = checkpoint_fs::dt_unknown_test::force_unknown_entries();
        let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
        assert_eq!(state_of(&verdict), VERIFY_INTACT, "{verdict:?}");
        let rows = findings(&verdict);
        let row = rows
            .iter()
            .find(|row| field(row, "q").and_then(JsonValue::as_str) == Some("object-present"))
            .expect("object-present row");
        assert_eq!(
            field(row, "gone").and_then(JsonValue::as_str),
            Some("retired")
        );
    }

    // Part 2: metadata failure on the DT_UNKNOWN run dir is CANNOT TELL, not DAMAGED.
    {
        let _unknown = checkpoint_fs::dt_unknown_test::force_unknown_entries();
        let _meta = checkpoint_fs::dt_unknown_test::on_metadata(|rel| {
            if rel == "gc/2026-01-30T00-00-00-000Z" {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected EACCES on gc run metadata",
                ));
            }
            Ok(())
        });
        let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
        assert_eq!(state_of(&verdict), VERIFY_CANNOT_TELL, "{verdict:?}");
        let rows = findings(&verdict);
        let row = rows
            .iter()
            .find(|row| field(row, "q").and_then(JsonValue::as_str) == Some("object-present"))
            .expect("object-present row");
        assert_eq!(
            field(row, "state").and_then(JsonValue::as_str),
            Some(VERIFY_CANNOT_TELL)
        );
        assert_eq!(
            field(row, "gone").and_then(JsonValue::as_str),
            Some("receipts-unreadable")
        );
    }

    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

#[test]
fn verify_orphan_scan_under_dt_unknown_reports_metadata_failure_as_cannot_tell() {
    let store_copy = fixture_copy("single-files", "dt-unknown-orphans");
    let orphan_bytes = b"an unreferenced orphan blob\n";
    let orphan_hash = checkpoint_format::sha256_hex(orphan_bytes);
    let shard = &orphan_hash[..2];
    let shard_dir = store_copy.join("objects").join(shard);
    std::fs::create_dir_all(&shard_dir).expect("shard dir");
    std::fs::write(shard_dir.join(&orphan_hash), orphan_bytes).expect("orphan");

    let store = StoreReader::new(&store_copy);

    // Part 1: under DT_UNKNOWN, the shard resolves as a dir and the orphan is counted.
    {
        let _unknown = checkpoint_fs::dt_unknown_test::force_unknown_entries();
        let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
        assert_eq!(state_of(&verdict), VERIFY_INTACT, "{verdict:?}");
        assert_eq!(
            field(&verdict, "orphans")
                .and_then(|o| field(o, "objects"))
                .and_then(JsonValue::as_int),
            Some(1)
        );
    }

    // Part 2: metadata failure on the DT_UNKNOWN shard reports CANNOT TELL, not an orphan.
    {
        let blocked = format!("objects/{shard}");
        let _unknown = checkpoint_fs::dt_unknown_test::force_unknown_entries();
        let _meta = checkpoint_fs::dt_unknown_test::on_metadata(move |rel| {
            if rel == blocked {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected EACCES on shard metadata",
                ));
            }
            Ok(())
        });
        let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
        assert_eq!(state_of(&verdict), VERIFY_CANNOT_TELL, "{verdict:?}");
        let rows = findings(&verdict);
        assert!(
            rows.iter()
                .any(|row| field(row, "q").and_then(JsonValue::as_str)
                    == Some("objects-enumerable")
                    && field(row, "state").and_then(JsonValue::as_str) == Some(VERIFY_CANNOT_TELL)),
            "expected objects-enumerable cannot-tell finding: {rows:?}"
        );
    }

    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}
