//! Hostile tests: damaged, truncated, forged, unreadable, oversized, and
//! escaping stores, plus destination-side attacks. Every store here is
//! minted from checkpoint-format primitives by the test support module —
//! no engine crate participates.

mod support;

use std::path::Path;

use checkpoint_format::{JsonObject, JsonValue};
use support::*;

// -- small JSON accessors over the report ----------------------------------

fn get<'a>(value: &'a JsonValue, key: &str) -> &'a JsonValue {
    value
        .as_object()
        .and_then(|o| o.get(key))
        .unwrap_or_else(|| panic!("report has no {key}: {value:?}"))
}

fn get_str<'a>(value: &'a JsonValue, key: &str) -> &'a str {
    get(value, key)
        .as_str()
        .unwrap_or_else(|| panic!("{key} is not a string"))
}

fn member<'a>(list: &'a JsonValue, id_key: &str, id: &str) -> &'a JsonValue {
    get(list, "list")
        .as_array()
        .unwrap()
        .iter()
        .find(|row| get(row, id_key).as_str() == Some(id))
        .unwrap_or_else(|| panic!("no {id_key}={id} in {list:?}"))
}

fn verdict_of(report: &JsonValue) -> &str {
    get_str(report, "verdict")
}

// -- damage classes ---------------------------------------------------------

#[test]
fn truncated_record_is_damaged_not_served() {
    let temp = TempDir::new("truncated-record");
    let (id, _) = mint_store(temp.path());
    // Truncate the record mid-content.
    let rel = format!("records/{}/{}.json", &id[..2], id);
    let path = temp.path().join(&rel);
    let bytes = std::fs::read(&path).unwrap();
    std::fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();

    let (code, report) = run_binary(temp.path(), None);
    assert_eq!(code, 1);
    assert_eq!(verdict_of(&report), "damaged");
    let record = member(get(&report, "records"), "filed_id", &id);
    assert_eq!(get_str(record, "state"), "damaged");
    assert_eq!(get_str(record, "code"), "json/malformed");
    // The walk cannot read it either: cannot-tell, never a shorter set.
    assert_eq!(
        get(get(&report, "reachability"), "complete"),
        &JsonValue::Bool(false)
    );
    assert_eq!(
        get_str(get(&report, "reachability"), "reason"),
        "record-unreadable"
    );
    // Reconstruct excludes it and names it.
    let excluded = get(get(&report, "reconstruction"), "excluded")
        .as_array()
        .unwrap();
    assert!(excluded
        .iter()
        .any(|row| get_str(row, "id") == id && get_str(row, "kind") == "record"));
}

#[test]
fn tampered_record_fails_id_and_serial_tamper_fails_integrity() {
    // id-mismatch: change a content field without recomputing.
    let temp = TempDir::new("id-mismatch");
    let (id, _) = mint_store(temp.path());
    let rel = format!("records/{}/{}.json", &id[..2], id);
    let path = temp.path().join(&rel);
    let text = std::fs::read_to_string(&path).unwrap();
    let mut record = checkpoint_format::parse_json(&text)
        .unwrap()
        .into_object()
        .unwrap();
    record.set("project_id", JsonValue::from("forged/project"));
    let forged = checkpoint_format::canonicalize(&JsonValue::Object(record)).unwrap();
    std::fs::write(&path, forged).unwrap();

    let (code, report) = run_binary(temp.path(), None);
    assert_eq!(code, 1);
    let record = member(get(&report, "records"), "filed_id", &id);
    assert_eq!(get_str(record, "state"), "damaged");
    assert_eq!(get_str(record, "code"), "record/id-mismatch");

    // integrity-mismatch: derived-key tamper leaves id intact.
    let temp = TempDir::new("integrity-mismatch");
    let (id, _) = mint_store(temp.path());
    let rel = format!("records/{}/{}.json", &id[..2], id);
    let path = temp.path().join(&rel);
    let text = std::fs::read_to_string(&path).unwrap();
    let mut record = checkpoint_format::parse_json(&text)
        .unwrap()
        .into_object()
        .unwrap();
    record.set("short_serial", JsonValue::from("zzzzzzzz"));
    let forged = checkpoint_format::canonicalize(&JsonValue::Object(record)).unwrap();
    std::fs::write(&path, forged).unwrap();

    let (_, report) = run_binary(temp.path(), None);
    let record = member(get(&report, "records"), "filed_id", &id);
    assert_eq!(get_str(record, "state"), "damaged");
    assert_eq!(get_str(record, "code"), "record/integrity-mismatch");
}

#[test]
fn unknown_schema_major_is_refused_even_with_valid_hashes() {
    let temp = TempDir::new("schema-major");
    let (id, _) = mint_store(temp.path());
    let rel = format!("records/{}/{}.json", &id[..2], id);
    let path = temp.path().join(&rel);
    let text = std::fs::read_to_string(&path).unwrap();
    let mut record = checkpoint_format::parse_json(&text)
        .unwrap()
        .into_object()
        .unwrap();
    record.set("schema_version", JsonValue::from("2.0"));
    // Re-stamp both hashes: the forger did everything right except the
    // major. The refusal must be the schema gate, not a hash mismatch.
    let new_id = checkpoint_format::records::compute_id(&record).unwrap();
    record.set("id", JsonValue::from(new_id.as_str()));
    record.set("short_serial", JsonValue::from(&new_id.as_str()[..8]));
    let integrity = checkpoint_format::records::compute_integrity(&record).unwrap();
    record.set("integrity", JsonValue::from(integrity.as_str()));
    let forged = checkpoint_format::canonicalize(&JsonValue::Object(record)).unwrap();
    std::fs::write(&path, forged).unwrap();

    let (code, report) = run_binary(temp.path(), None);
    assert_eq!(code, 1);
    let record = member(get(&report, "records"), "filed_id", &id);
    assert_eq!(get_str(record, "state"), "damaged");
    assert_eq!(get_str(record, "code"), "record/unknown-schema-major");
}

#[test]
fn corrupt_and_truncated_blobs_are_damaged_with_the_actual_hash_named() {
    type Mutation = (&'static str, fn(&mut Vec<u8>));
    let mutates: [Mutation; 2] = [
        ("corrupt", |b| b[0] ^= 0xFF),
        ("truncated", |b| b.truncate(b.len() / 2)),
    ];
    for (tag, mutate) in mutates {
        let temp = TempDir::new(tag);
        let (_, content_hash) = mint_store(temp.path());
        let rel = format!("objects/{}/{}", &content_hash[..2], content_hash);
        let path = temp.path().join(&rel);
        let mut bytes = std::fs::read(&path).unwrap();
        mutate(&mut bytes);
        std::fs::write(&path, &bytes).unwrap();

        let (code, report) = run_binary(temp.path(), None);
        assert_eq!(code, 1, "{tag}");
        assert_eq!(verdict_of(&report), "damaged");
        let blob = member(get(&report, "blobs"), "hash", &content_hash);
        assert_eq!(get_str(blob, "state"), "damaged", "{tag}");
        assert_eq!(get_str(blob, "code"), "cas/corrupt-object", "{tag}");
        let actual = get_str(blob, "actual_hash");
        assert_eq!(actual, checkpoint_format::sha256_hex(&bytes), "{tag}");
        // A damaged referenced blob must flip reachability.complete to false
        // while keeping the blob marked in reachability.objects.
        let reach = get(&report, "reachability");
        assert_eq!(get(reach, "complete"), &JsonValue::Bool(false), "{tag}");
        assert_eq!(get_str(reach, "reason"), "object-unreadable", "{tag}");
        let detail = get(reach, "detail");
        assert_eq!(get_str(detail, "kind"), "blob", "{tag}");
        assert_eq!(get_str(detail, "id"), content_hash.as_str(), "{tag}");
        assert_eq!(get_str(detail, "code"), "cas/corrupt-object", "{tag}");
        let expected_key = format!("blob:{content_hash}");
        assert!(
            get(reach, "objects")
                .as_array()
                .unwrap()
                .iter()
                .any(|o| get_str(o, "key") == expected_key),
            "{tag}: damaged referenced blob must remain marked in reachability.objects"
        );
        // Corrupt bytes are never served: reconstruction excludes the blob.
        let dest = TempDir::new(&format!("{tag}-dest"));
        let (code, report) = run_binary(temp.path(), Some(dest.path()));
        assert_eq!(code, 1, "{tag}");
        assert!(!dest
            .path()
            .join(format!("objects/{}/{}", &content_hash[..2], content_hash))
            .exists());
        let receipt = get(&report, "receipt");
        assert!(get(receipt, "excluded_count").as_int().unwrap() >= 1);
    }
}

#[test]
fn unreferenced_damaged_blob_keeps_reachability_complete() {
    let temp = TempDir::new("orphan-damaged-blob");
    let _ = mint_store(temp.path());
    // Plant a corrupt blob at a valid address that NO root reaches.
    let fake_hash = "ab".repeat(32);
    write_member(
        temp.path(),
        &format!("objects/ab/{fake_hash}"),
        b"corrupt unreferenced bytes",
    );

    let (code, report) = run_binary(temp.path(), None);
    assert_eq!(code, 1);
    assert_eq!(verdict_of(&report), "damaged");
    let reach = get(&report, "reachability");
    assert_eq!(
        get(reach, "complete"),
        &JsonValue::Bool(true),
        "an unreferenced damaged blob must not poison reachability completeness"
    );
}

#[test]
fn misfiled_record_is_reported_and_refiled_under_its_verified_id() {
    let temp = TempDir::new("misfiled-record");
    let (id, _) = mint_store(temp.path());
    // Move the authentic record to a wrong shard + wrong filename.
    let good = format!("records/{}/{}.json", &id[..2], id);
    let wrong_id = "0".repeat(64);
    let bad = format!("records/00/{wrong_id}.json");
    let bytes = std::fs::read(temp.path().join(&good)).unwrap();
    std::fs::remove_file(temp.path().join(&good)).unwrap();
    write_member(temp.path(), &bad, &bytes);

    let (code, report) = run_binary(temp.path(), None);
    let record = member(get(&report, "records"), "filed_id", &wrong_id);
    assert_eq!(get_str(record, "state"), "authentic");
    assert_eq!(get(record, "misfiled"), &JsonValue::Bool(true));
    assert_eq!(get_str(record, "id"), id.as_str());
    // The head names the verified id, so the walk still resolves (records
    // are read by path and answer the CONTENT's id).
    assert_eq!(verdict_of(&report), "intact");
    assert_eq!(code, 0);

    // Reconstruction re-shelves it under the verified id.
    let dest = TempDir::new("misfiled-dest");
    let (code, _) = run_binary(temp.path(), Some(dest.path()));
    assert_eq!(code, 0);
    assert!(dest.path().join(&good).exists());
    assert!(!dest.path().join(&bad).exists());
}

#[test]
fn misplaced_blob_is_refiled_under_the_hash_its_bytes_prove() {
    let temp = TempDir::new("misplaced-blob");
    let _ = mint_store(temp.path());
    // Content at a junk path: objects/zz/not-an-address. The name was never
    // the authority; the hash of the bytes is.
    let content = b"content with a lying name";
    let actual = checkpoint_format::sha256_hex(content);
    write_member(temp.path(), "objects/zz/not-an-address", content);

    let (_, report) = run_binary(temp.path(), None);
    let blobs = get(get(&report, "blobs"), "list").as_array().unwrap();
    let stray = blobs
        .iter()
        .find(|b| b.as_object().and_then(|o| o.get("misplaced")) == Some(&JsonValue::Bool(true)))
        .expect("the misplaced blob is flagged");
    assert_eq!(get_str(stray, "state"), "authentic");
    assert_eq!(get_str(stray, "actual_hash"), actual.as_str());

    let dest = TempDir::new("misplaced-dest");
    let (code, _) = run_binary(temp.path(), Some(dest.path()));
    assert_eq!(code, 0);
    assert!(dest
        .path()
        .join(format!("objects/{}/{}", &actual[..2], actual))
        .exists());
    assert!(!dest.path().join("objects/zz").exists());
}

#[test]
fn deep_chains_diamonds_and_dangling_parents_terminate() {
    let temp = TempDir::new("walks");
    write_config(temp.path());
    // A 200-record chain with a diamond grafted on (diamonds are legal;
    // per-path revisits are stopped by the seen-set).
    let mut previous: Option<String> = None;
    let mut ids = Vec::new();
    for index in 0..200 {
        let parents: Vec<&str> = previous.as_deref().into_iter().collect();
        let record = mint_record(
            &format!("2026-01-05T00:{:02}:00.000Z", index % 60),
            parents,
            JsonObject::new(),
        );
        let id = record_id(&record);
        write_record(temp.path(), &record);
        previous = Some(id.clone());
        ids.push(id);
    }
    // Diamond: two children of ids[0], one grandchild naming both (the walk
    // tolerates >1 parents on READ even though the writer refuses to mint
    // them — W1 is a write-side law).
    let left = mint_record("2026-01-06T00:00:00.000Z", vec![&ids[0]], JsonObject::new());
    let right = mint_record("2026-01-06T00:01:00.000Z", vec![&ids[0]], JsonObject::new());
    let left_id = record_id(&left);
    let right_id = record_id(&right);
    write_record(temp.path(), &left);
    write_record(temp.path(), &right);
    let join = mint_record(
        "2026-01-06T00:02:00.000Z",
        vec![&left_id, &right_id],
        JsonObject::new(),
    );
    let join_id = record_id(&join);
    write_record(temp.path(), &join);
    // A dangling parent: names a record that is not on disk.
    let dangling = mint_record(
        "2026-01-06T00:03:00.000Z",
        vec!["ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"],
        JsonObject::new(),
    );
    let dangling_id = record_id(&dangling);
    write_record(temp.path(), &dangling);

    write_head(temp.path(), "main", &ids[199], false);
    write_current_head(temp.path(), "main");

    let (_, report) = run_binary(temp.path(), None);
    // The chain is complete from main; the diamond/join/dangling records
    // are orphans (nothing roots them) — reported, never damage.
    let reach = get(&report, "reachability");
    assert_eq!(get(reach, "complete"), &JsonValue::Bool(true));
    assert_eq!(get(reach, "records"), &JsonValue::Int(200));
    let orphans = get(get(&report, "orphans"), "records").as_array().unwrap();
    for id in [&left_id, &right_id, &join_id, &dangling_id] {
        assert!(orphans.iter().any(|o| o.as_str() == Some(id.as_str())));
    }
    assert_eq!(verdict_of(&report), "intact");

    // Root the dangling-parent record too: the walk must answer
    // record-pruned-or-absent (cannot-tell), and terminate.
    write_head(temp.path(), "side", &dangling_id, false);
    let (code, report) = run_binary(temp.path(), None);
    let reach = get(&report, "reachability");
    assert_eq!(get(reach, "complete"), &JsonValue::Bool(false));
    assert_eq!(get_str(reach, "reason"), "record-pruned-or-absent");
    // A referenced record that is gone is damage (D1), so the store verdict
    // is damaged even though every member ON DISK is authentic.
    assert_eq!(verdict_of(&report), "damaged");
    assert_eq!(code, 1);
}

#[test]
fn cyclic_frontier_cannot_loop_the_walk() {
    // Authentic parent cycles are unconstructible (a record's parents feed
    // its own id, so a cycle needs a sha256 fixed point). The walk's
    // obligation is termination on whatever IS on disk; drive it directly
    // with a synthetic cycle to prove the seen-set bound.
    use checkpoint_salvage::journal::JournalScan;
    use checkpoint_salvage::reach::{collect_roots, reachable_objects};
    use checkpoint_salvage::scan::*;
    use checkpoint_salvage::verdict::State;

    let a = "aa".repeat(32);
    let b = "bb".repeat(32);
    let record = |id: &str, parent: &str| RecordScan {
        filed_id: id.to_string(),
        state: State::Authentic,
        verified_id: Some(id.to_string()),
        record: Some(JsonObject::from([
            ("id", JsonValue::from(id)),
            ("parents", JsonValue::Array(vec![JsonValue::from(parent)])),
        ])),
        bytes: 100,
        misfiled: false,
        rel_path: format!("records/{}/{}.json", &id[..2], id),
    };
    let scan = StoreScan {
        config: State::Absent,
        config_value: None,
        current_head: State::Absent,
        current_name: None,
        heads_dir: DirScan { state: State::Intact },
        heads: vec![HeadScan {
            file: "main.json".to_string(),
            state: State::Intact,
            head: Some(
                checkpoint_format::decode_head(&format!(
                    "{{\"name\":\"main\",\"checkpoint_id\":\"{a}\",\"promoted\":false,\"forked_from\":null,\"created_at\":\"t\",\"updated_at\":\"t\"}}"
                ))
                .unwrap(),
            ),
            name_mismatch: false,
            bytes: 0,
        }],
        records_dir: DirScan { state: State::Intact },
        records: vec![record(&a, &b), record(&b, &a)],
        objects_dir: DirScan { state: State::Intact },
        blobs: vec![],
        journal: JournalScan {
            state: State::Absent,
            rows: vec![],
            intact_rows: 0,
            witness_digest: checkpoint_format::sha256_hex(b""),
            rows_truncated: false,
            total_lines: 0,
            torn_tail: None,
            bytes: 0,
            payload: vec![],
        },
        packed_sources: Default::default(),
        restore_intent: State::Absent,
        restore_intent_value: None,
        quarantine: State::Absent,
        quarantine_files: vec![],
        unknown_members: vec![],
        unknown_members_state: State::Intact,
        authentic_records: [(a.clone(), 0), (b.clone(), 1)].into_iter().collect(),
    };
    let (roots, failure) = collect_roots(&scan);
    assert!(failure.is_none());
    let temp = TempDir::new("cycle-walk");
    let root = checkpoint_fs::PlatformRootedDir::open(temp.path()).unwrap();
    let walk = reachable_objects(
        &scan,
        &root,
        &roots,
        &checkpoint_fs::budget::BudgetPolicy::new(),
    );
    assert!(walk.complete, "cycle must not poison completeness");
    assert_eq!(walk.records, 2, "both records marked exactly once each");
}

// -- three-state honesty ----------------------------------------------------

// POSIX-only: manufactures EACCES via mode 0o000 permission bits (and the
// root guard below is a POSIX uid concept).
#[cfg(unix)]
#[test]
fn unreadable_member_is_cannot_tell_never_damage() {
    // FAIL HARD as root: chmod 000 does not deny root, so a root run
    // cannot produce this evidence — say so red, never green.
    assert!(
        !running_as_root(),
        "unreadable_member_is_cannot_tell_never_damage requires a non-root run (chmod 000 does not deny root)"
    );
    let temp = TempDir::new("unreadable");
    let (id, _) = mint_store(temp.path());
    let rel = format!("records/{}/{}.json", &id[..2], id);
    let path = temp.path().join(&rel);
    deny_read(&path);

    let (code, report) = run_binary(temp.path(), None);
    restore_read(&path);
    assert_eq!(code, 3);
    assert_eq!(verdict_of(&report), "cannot-tell");
    let record = member(get(&report, "records"), "filed_id", &id);
    assert_eq!(get_str(record, "state"), "unreadable");
    assert_eq!(get_str(record, "code"), "EACCES");
    // The walk reports record-unreadable and stays incomplete.
    let reach = get(&report, "reachability");
    assert_eq!(get(reach, "complete"), &JsonValue::Bool(false));
    assert_eq!(get_str(reach, "reason"), "record-unreadable");
}

#[test]
fn budget_exhaustion_is_cannot_tell_and_reads_nothing_past_the_budget() {
    let temp = TempDir::new("budget");
    let _ = mint_store(temp.path());
    // A sparse 5 MiB record (calibrated budget: 4 MiB) and a sparse 300 MiB
    // blob (budget: 256 MiB) — refused from the handle's measured size
    // BEFORE a byte is read, so the sparse files cost no I/O.
    let fake_record = "ff".repeat(32);
    let record_path = temp.path().join(format!(
        "records/{}/{}.json",
        &fake_record[..2],
        fake_record
    ));
    std::fs::create_dir_all(record_path.parent().unwrap()).unwrap();
    std::fs::File::create(&record_path)
        .unwrap()
        .set_len(5 * 1024 * 1024)
        .unwrap();
    let fake_blob = "ee".repeat(32);
    let blob_path = temp
        .path()
        .join(format!("objects/{}/{}", &fake_blob[..2], fake_blob));
    std::fs::create_dir_all(blob_path.parent().unwrap()).unwrap();
    std::fs::File::create(&blob_path)
        .unwrap()
        .set_len(300 * 1024 * 1024)
        .unwrap();

    let (code, report) = run_binary(temp.path(), None);
    assert_eq!(code, 3);
    assert_eq!(verdict_of(&report), "cannot-tell");
    let record = member(get(&report, "records"), "filed_id", &fake_record);
    assert_eq!(get_str(record, "state"), "unreadable");
    assert_eq!(get_str(record, "code"), "fs/budget-exceeded");
    let blob = member(get(&report, "blobs"), "hash", &fake_blob);
    assert_eq!(get_str(blob, "state"), "unreadable");
    assert_eq!(get_str(blob, "code"), "fs/budget-exceeded");
}

#[test]
fn torn_journal_tail_is_tolerated_and_reported_interior_is_damage() {
    // Tail tear: tolerated, reported, healed at reconstruction.
    let temp = TempDir::new("torn-tail");
    let (id, _) = mint_store(temp.path());
    let journal = temp.path().join("journal.jsonl");
    let mut text = std::fs::read(&journal).unwrap();
    text.extend_from_slice(b"{\"seq\":2,\"ts\":\"2026-01-05T00:01:");
    std::fs::write(&journal, &text).unwrap();

    let (code, report) = run_binary(temp.path(), None);
    assert_eq!(code, 0);
    let journal_row = get(&report, "journal");
    assert_eq!(get_str(journal_row, "state"), "intact");
    assert_eq!(
        get(journal_row, "torn_tail_tolerated"),
        &JsonValue::Bool(true)
    );
    assert_eq!(get(journal_row, "entries"), &JsonValue::Int(1));

    // Reconstruction heals the tear: the torn bytes do not survive.
    let dest = TempDir::new("torn-tail-dest");
    let (code, report) = run_binary(temp.path(), Some(dest.path()));
    assert_eq!(code, 0);
    let rebuilt = std::fs::read_to_string(dest.path().join("journal.jsonl")).unwrap();
    assert_eq!(rebuilt.lines().count(), 1);
    assert!(rebuilt.contains(&id));
    assert_eq!(
        get(get(&report, "receipt"), "journal_torn_tail_dropped"),
        &JsonValue::Bool(true)
    );

    // Interior tear: damage. Something rewrote this file.
    let temp = TempDir::new("torn-interior");
    let (id, _) = mint_store(temp.path());
    let journal = temp.path().join("journal.jsonl");
    let original = std::fs::read_to_string(&journal).unwrap();
    std::fs::write(&journal, format!("{{torn\n{original}")).unwrap();

    let (code, report) = run_binary(temp.path(), None);
    assert_eq!(code, 1);
    let journal_row = get(&report, "journal");
    assert_eq!(get_str(journal_row, "state"), "damaged");
    assert_eq!(get_str(journal_row, "code"), "journal/torn-interior");
    assert_eq!(verdict_of(&report), "damaged");
    // The journal is not re-published; the record it rooted is kept
    // reachable through the head.
    let dest = TempDir::new("torn-interior-dest");
    let (code, _) = run_binary(temp.path(), Some(dest.path()));
    assert_eq!(code, 1);
    assert!(!dest.path().join("journal.jsonl").exists());
    let rebuilt_id_path = format!("records/{}/{}.json", &id[..2], id);
    assert!(dest.path().join(&rebuilt_id_path).exists());
}

#[test]
fn missing_and_dangling_heads_are_real_states() {
    let temp = TempDir::new("dangling");
    let (id, _) = mint_store(temp.path());
    // Remove the head file: current-head now dangles — a real state, not
    // damage. The journal still roots the record.
    std::fs::remove_file(temp.path().join("heads/main.json")).unwrap();

    let (code, report) = run_binary(temp.path(), None);
    assert_eq!(code, 0);
    assert_eq!(verdict_of(&report), "intact");
    let current = get(&report, "current_head");
    assert_eq!(get_str(current, "name"), "main");
    assert_eq!(get(current, "dangling"), &JsonValue::Bool(true));
    // The record remains reachable via the journal root.
    let reach = get(&report, "reachability");
    assert_eq!(get(reach, "complete"), &JsonValue::Bool(true));
    let key = format!("record:{id}");
    let objects = get(reach, "objects").as_array().unwrap();
    let object = objects
        .iter()
        .find(|o| get_str(o, "key") == key)
        .expect("record still rooted");
    assert!(get(object, "roots")
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r.as_str() == Some("journal:checkpoint:main")));
}

#[test]
fn tampered_config_is_damaged_and_never_restamped() {
    let temp = TempDir::new("config-tampered");
    let _ = mint_store(temp.path());
    let config_path = temp.path().join("store.json");
    let mut config = checkpoint_format::parse_json(&std::fs::read_to_string(&config_path).unwrap())
        .unwrap()
        .into_object()
        .unwrap();
    config.set("project_id", JsonValue::from("forged/project"));
    let forged = checkpoint_format::canonicalize(&JsonValue::Object(config)).unwrap();
    std::fs::write(&config_path, forged).unwrap();

    let (code, report) = run_binary(temp.path(), None);
    assert_eq!(code, 1);
    let config = get(&report, "config");
    assert_eq!(get_str(config, "state"), "damaged");
    assert_eq!(get_str(config, "code"), "store/config-tampered");

    // Reconstruction excludes the config rather than minting a new claim.
    let dest = TempDir::new("config-dest");
    let (code, report) = run_binary(temp.path(), Some(dest.path()));
    assert_eq!(code, 1);
    assert!(!dest.path().join("store.json").exists());
    let excluded = get(get(&report, "reconstruction"), "excluded")
        .as_array()
        .unwrap();
    assert!(excluded.iter().any(|row| get_str(row, "kind") == "config"
        && get(row, "reason")
            .as_str()
            .unwrap()
            .contains("store/config-tampered")));
}

#[test]
fn unknown_lane_is_cannot_tell_not_empty() {
    let temp = TempDir::new("unknown-lane");
    let (id, _) = mint_store(temp.path());
    // Add a lane this build has no codec for, re-stamping honestly.
    let rel = format!("records/{}/{}.json", &id[..2], id);
    let path = temp.path().join(&rel);
    let mut record = checkpoint_format::parse_json(&std::fs::read_to_string(&path).unwrap())
        .unwrap()
        .into_object()
        .unwrap();
    // The future lane's manifest blob exists on disk (content-addressed,
    // authentic) — the unknown-ness is about the CODEC, not the bytes.
    let future_manifest = checkpoint_format::canonicalize(&JsonValue::Object(JsonObject::from([
        ("lane", JsonValue::from("future")),
        ("codec_version", JsonValue::Int(7)),
        ("payload", JsonValue::Object(JsonObject::new())),
    ])))
    .unwrap()
    .into_bytes();
    let future_hash = checkpoint_format::sha256_hex(&future_manifest);
    write_member(
        temp.path(),
        &format!("objects/{}/{}", &future_hash[..2], future_hash),
        &future_manifest,
    );
    let mut lanes = record.get("lanes").unwrap().as_object().unwrap().clone();
    lanes.set(
        "future",
        JsonValue::Object(JsonObject::from([
            ("codec_version", JsonValue::Int(7)),
            ("manifest_hash", JsonValue::from(future_hash)),
        ])),
    );
    record.set("lanes", JsonValue::Object(lanes));
    let new_id = checkpoint_format::records::compute_id(&record).unwrap();
    record.set("id", JsonValue::from(new_id.as_str()));
    record.set("short_serial", JsonValue::from(&new_id.as_str()[..8]));
    let integrity = checkpoint_format::records::compute_integrity(&record).unwrap();
    record.set("integrity", JsonValue::from(integrity.as_str()));
    let forged = checkpoint_format::canonicalize(&JsonValue::Object(record)).unwrap();
    std::fs::remove_file(&path).unwrap();
    let new_rel = format!("records/{}/{}.json", &new_id.as_str()[..2], new_id.as_str());
    write_member(temp.path(), &new_rel, forged.as_bytes());
    // Repoint the head at the new record id.
    write_head(temp.path(), "main", new_id.as_str(), false);
    write_journal(temp.path(), &[journal_row(2, "main", new_id.as_str())]);

    let (code, report) = run_binary(temp.path(), None);
    assert_eq!(code, 3);
    assert_eq!(verdict_of(&report), "cannot-tell");
    let reach = get(&report, "reachability");
    assert_eq!(get(reach, "complete"), &JsonValue::Bool(false));
    assert_eq!(get_str(reach, "reason"), "lane-unknown");
}

// -- containment attacks -----------------------------------------------------

#[test]
fn source_symlink_escape_is_contained_and_cannot_tell() {
    let temp = TempDir::new("symlink-source");
    let _ = mint_store(temp.path());
    // Outside content the scanner must never see.
    let outside = TempDir::new("symlink-outside");
    write_member(outside.path(), "ff/forged.json", b"{\"id\":\"forged\"}");
    // Replace records/ with a symlink pointing outside.
    let records = temp.path().join("records");
    let saved = temp.path().join("records-saved");
    std::fs::rename(&records, &saved).unwrap();
    plant_symlink(outside.path(), &records);

    let (code, report) = run_binary(temp.path(), None);
    assert_eq!(code, 3);
    // The records dir is cannot-tell (symlink component, never followed)…
    let records_row = get(&report, "records");
    assert_eq!(get_str(records_row, "state"), "unreadable");
    // …and no outside byte ever entered the report.
    assert!(!format!("{report:?}").contains("forged"));
    assert_eq!(verdict_of(&report), "cannot-tell");
}

#[test]
fn destination_symlink_escape_is_refused_and_writes_nothing_outside() {
    let temp = TempDir::new("symlink-dest-source");
    let _ = mint_store(temp.path());
    let outside = TempDir::new("symlink-dest-outside");
    let dest = TempDir::new("symlink-dest");
    // Plant a symlink at dest/records pointing outside.
    plant_symlink(outside.path(), &dest.path().join("records"));

    let (code, report) = run_binary(temp.path(), Some(dest.path()));
    // dest is not empty (it holds the symlink) → dest-not-empty refusal
    // before any write. Either way the law: nothing lands outside.
    assert_eq!(code, 2);
    assert_eq!(
        get_str(get(&report, "error"), "code"),
        "recover/dest-not-empty"
    );
    assert_eq!(
        std::fs::read_dir(outside.path()).unwrap().count(),
        0,
        "a byte escaped the destination"
    );
}

#[test]
fn destination_discipline_refuses_non_empty_source_and_nested_targets() {
    let temp = TempDir::new("dest-law");
    let _ = mint_store(temp.path());

    // Non-empty destination.
    let dest = TempDir::new("dest-nonempty");
    std::fs::write(dest.path().join("occupant"), b"x").unwrap();
    let (code, report) = run_binary(temp.path(), Some(dest.path()));
    assert_eq!(code, 2);
    assert_eq!(
        get_str(get(&report, "error"), "code"),
        "recover/dest-not-empty"
    );

    // Destination IS the source.
    let (code, report) = run_binary(temp.path(), Some(temp.path()));
    assert_eq!(code, 2);
    assert_eq!(
        get_str(get(&report, "error"), "code"),
        "recover/dest-inside-source"
    );

    // Destination INSIDE the source.
    let nested = temp.path().join("nested-dest");
    let (code, report) = run_binary(temp.path(), Some(&nested));
    assert_eq!(code, 2);
    assert_eq!(
        get_str(get(&report, "error"), "code"),
        "recover/dest-inside-source"
    );
    assert!(!nested.exists());
}

#[test]
fn reconstruct_an_intact_store_byte_for_byte() {
    let temp = TempDir::new("roundtrip");
    let _ = mint_store(temp.path());
    let dest = TempDir::new("roundtrip-dest");
    let (code, report) = run_binary(temp.path(), Some(dest.path()));
    assert_eq!(code, 0);
    assert_eq!(verdict_of(&report), "intact");
    // Every source member landed byte-identical.
    for (rel, hash) in tree_hashes(temp.path()) {
        let dest_file = dest.path().join(&rel);
        assert!(dest_file.exists(), "{rel} missing from reconstruction");
        let bytes = std::fs::read(&dest_file).unwrap();
        assert_eq!(
            checkpoint_format::sha256_hex(&bytes),
            hash,
            "{rel} bytes differ"
        );
    }
    // And the reconstructed store itself assesses intact.
    let (code, report) = run_binary(dest.path(), None);
    assert_eq!(code, 0);
    assert_eq!(verdict_of(&report), "intact");
}

// -- platform helpers --------------------------------------------------------

/// Plant a symlink whose stored target is exactly `target`. Directory
/// targets get directory links where the platform distinguishes them.
#[cfg(unix)]
fn plant_symlink(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}

#[cfg(windows)]
fn plant_symlink(target: &Path, link: &Path) {
    if target.is_dir() {
        std::os::windows::fs::symlink_dir(target, link).unwrap();
    } else {
        std::os::windows::fs::symlink_file(target, link).unwrap();
    }
}

#[cfg(unix)]
fn deny_read(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
}

#[cfg(unix)]
fn restore_read(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
}

#[cfg(unix)]
fn running_as_root() -> bool {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).trim() == "0")
        .unwrap_or(false)
}
