use super::support::{
    add_lane_to_tip, field, findings, first_blob, fixture_copy, manifest_blob, state_of,
    tip_and_parent,
};
use checkpoint_format::JsonValue;
use checkpoint_history::store::StoreReader;
use checkpoint_integrity::verify::{
    verify_store, VERIFY_CANNOT_TELL, VERIFY_DAMAGED, VERIFY_INTACT,
};

/// The one finding a store with sealed values and no damage has.
fn sealed_finding(verdict: &JsonValue) -> JsonValue {
    assert_eq!(state_of(verdict), VERIFY_CANNOT_TELL);
    let rows = findings(verdict);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        field(&rows[0], "q").and_then(JsonValue::as_str),
        Some("sealed-entries-open")
    );
    assert_eq!(
        field(&rows[0], "state").and_then(JsonValue::as_str),
        Some(VERIFY_CANNOT_TELL)
    );
    rows[0].clone()
}

#[test]
fn sealed_values_are_said_once_and_called_neither_damaged_nor_intact() {
    let store_copy = fixture_copy("full-lanes", "sealed");
    let verdict = verify_store(&StoreReader::new(&store_copy), true, || 0.0).expect("verify");
    let row = sealed_finding(&verdict);
    let sealed = field(&row, "sealed").and_then(JsonValue::as_int).unwrap();
    assert!(sealed > 1, "one finding for several values: {sealed}");
    assert_eq!(
        field(&row, "detail").and_then(JsonValue::as_str),
        Some(format!(
            "this checkpoint holds {sealed} sealed environment value(s), which this version of ckpt does not read; they are kept, and nothing is being claimed about them"
        ).as_str())
    );
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

/// Every hash is right here; only the manifest's shape is not one ckpt ever
/// wrote. What verify cannot follow it must not call intact.
#[test]
fn a_retired_lane_manifest_it_cannot_follow_is_never_intact() {
    let row = |row: &str| format!(r#"{{"providers":[{row}]}}"#);
    let env = |entries: &str| {
        row(&format!(
            r#"{{"provider":"process","scope":"process","entries":{entries}}}"#
        ))
    };
    let bad = "env/bad-manifest";
    for (tag, lane, payload, code) in [
        ("env-entries", "env", env(r#""not-an-array""#), Some(bad)),
        ("env-entry", "env", env("[null]"), Some(bad)),
        ("env-row", "env", row("42"), Some(bad)),
        (
            "env-no-entries",
            "env",
            row(r#"{"provider":"process","scope":"process"}"#),
            Some(bad),
        ),
        ("env-empty", "env", env("[]"), None),
        (
            "state-row",
            "state",
            r#"{"floors":[42]}"#.to_string(),
            Some("state/bad-manifest"),
        ),
        (
            "state-no-path",
            "state",
            r#"{"floors":[{"name":"a"}]}"#.to_string(),
            Some("state/bad-manifest"),
        ),
        (
            "state-good",
            "state",
            r#"{"floors":[{"name":"a","path":"/a"}]}"#.to_string(),
            None,
        ),
    ] {
        let store_copy = fixture_copy("single-files", tag);
        add_lane_to_tip(&store_copy, lane, &payload);
        let verdict = verify_store(&StoreReader::new(&store_copy), true, || 0.0).expect("verify");
        let rows = findings(&verdict);
        let Some(code) = code else {
            assert_eq!(state_of(&verdict), VERIFY_INTACT, "{tag}: {rows:?}");
            continue;
        };
        assert_eq!(state_of(&verdict), VERIFY_DAMAGED, "{tag}: {rows:?}");
        assert!(
            rows.iter().any(|row| {
                field(row, "q").and_then(JsonValue::as_str) == Some("lane-manifest-decodes")
                    && field(row, "lane").and_then(JsonValue::as_str) == Some(lane)
                    && field(row, "detail")
                        .and_then(JsonValue::as_str)
                        .is_some_and(|detail| detail.starts_with(code))
            }),
            "{tag}: {rows:?}"
        );
    }
}

#[test]
fn unreadable_object_is_cannot_tell_never_damage() {
    let store_copy = fixture_copy("single-files", "eacces");
    // chmod-based denial is a no-op for euid 0 — skip loudly.
    if std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .is_some_and(|uid| uid.trim() == "0")
    {
        eprintln!("SKIP-LOUD: running as root, chmod-based denial is ineffective");
        let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
        return;
    }
    let (_hash, blob) = first_blob(&store_copy);
    // Unix: mode 000. Windows has no mode bits to deny a read with; the real
    // equivalent is another process holding the file open with no sharing
    // (a sharing violation), which the OS reports as the access family.
    #[cfg(windows)]
    let _held_without_sharing = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&blob)
            .expect("hold the blob open exclusively")
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&blob).expect("meta").permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(&blob, perms).expect("chmod");
    }

    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, true, || 0.0).expect("verify");
    assert_eq!(state_of(&verdict), VERIFY_CANNOT_TELL);
    let rows = findings(&verdict);
    assert!(
        rows.iter().any(|row| {
            field(row, "q").and_then(JsonValue::as_str) == Some("object-verifies")
                && field(row, "state").and_then(JsonValue::as_str) == Some(VERIFY_CANNOT_TELL)
                && field(row, "detail")
                    .and_then(JsonValue::as_str)
                    .is_some_and(|d| d.starts_with("EACCES: "))
        }),
        "an EACCES cannot-tell row naming the object: {rows:?}"
    );
    // Restore permissions so the tempdir can be cleaned.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&blob).expect("meta").permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&blob, perms).expect("chmod back");
    }
    #[cfg(windows)]
    drop(_held_without_sharing);
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

#[test]
fn quick_can_never_say_intact_and_lists_no_rows() {
    let store_copy = fixture_copy("single-files", "quick");
    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, false, || 0.0).expect("verify");
    assert_eq!(state_of(&verdict), VERIFY_CANNOT_TELL);
    // Every referenced object is a cannot-tell COUNT but NOT a listed row.
    let objects = field(&verdict, "checked")
        .and_then(|c| field(c, "objects"))
        .and_then(JsonValue::as_int)
        .expect("objects");
    assert!(objects > 0);
    assert_eq!(
        field(&verdict, "counts")
            .and_then(|c| field(c, "cannot-tell"))
            .and_then(JsonValue::as_int),
        Some(objects)
    );
    assert!(
        findings(&verdict).is_empty(),
        "--quick suppresses the identical rows, never the arithmetic"
    );
    assert_eq!(
        field(&verdict, "read_data").and_then(JsonValue::as_bool),
        Some(false)
    );
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

#[test]
fn quick_still_catches_gone_bytes() {
    let store_copy = fixture_copy("single-files", "quickgone");
    let (_hash, blob) = first_blob(&store_copy);
    std::fs::remove_file(&blob).expect("remove blob");
    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, false, || 0.0).expect("verify");
    assert_eq!(state_of(&verdict), VERIFY_DAMAGED);
    let rows = findings(&verdict);
    assert!(
        rows.iter().any(|row| {
            field(row, "q").and_then(JsonValue::as_str) == Some("object-present")
                && field(row, "gone").and_then(JsonValue::as_str) == Some("unexplained")
        }),
        "{rows:?}"
    );
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

#[test]
fn a_torn_last_journal_line_is_tolerated_an_interior_tear_is_not() {
    let store_copy = fixture_copy("single-files", "journal-tail");
    // Torn FINAL line: a crash artifact, tolerated (the entries before it
    // are still history).
    let journal = store_copy.join("journal.jsonl");
    let original = std::fs::read_to_string(&journal).expect("journal");
    std::fs::write(&journal, format!("{original}{{\"seq\": 99, \"ts\": \"2026"))
        .expect("tear tail");
    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, true, || 0.0).expect("verify");
    assert_eq!(state_of(&verdict), VERIFY_INTACT);
    assert_eq!(
        field(&verdict, "journal")
            .and_then(|j| field(j, "state"))
            .and_then(JsonValue::as_str),
        Some(VERIFY_INTACT)
    );

    // Torn INTERIOR line: `journal/torn-interior` — a refusal, which
    // classifyError reads as damaged (it is not an OS condition).
    let mut lines: Vec<&str> = original.lines().collect();
    assert!(!lines.is_empty());
    lines.insert(0, "{torn interior");
    std::fs::write(&journal, lines.join("\n") + "\n").expect("tear interior");
    let verdict = verify_store(&store, true, || 0.0).expect("verify");
    assert_eq!(state_of(&verdict), VERIFY_DAMAGED);
    assert_eq!(
        field(&verdict, "journal")
            .and_then(|j| field(j, "entries"))
            .cloned(),
        Some(JsonValue::Null),
        "an unreadable journal never reads as an empty one"
    );
    let rows = findings(&verdict);
    assert!(
        rows.iter().any(|row| {
            field(row, "q").and_then(JsonValue::as_str) == Some("journal-readable")
                && field(row, "detail")
                    .and_then(JsonValue::as_str)
                    .is_some_and(|d| d.starts_with("journal/torn-interior: "))
        }),
        "{rows:?}"
    );
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

#[test]
fn a_directory_at_an_object_address_is_cannot_tell_eisdir() {
    // open()+read() of a directory fails EISDIR (a CANNOT_TELL_CODE); RootedDir
    // refuses fs/type-mismatch — verify maps the verdict back (crate docs).
    let store_copy = fixture_copy("single-files", "eisdir");
    let (_hash, blob) = first_blob(&store_copy);
    std::fs::remove_file(&blob).expect("remove blob");
    std::fs::create_dir_all(&blob).expect("directory in its place");
    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, true, || 0.0).expect("verify");
    assert_eq!(state_of(&verdict), VERIFY_CANNOT_TELL);
    let rows = findings(&verdict);
    assert!(
        rows.iter().any(|row| {
            field(row, "q").and_then(JsonValue::as_str) == Some("object-verifies")
                && field(row, "detail")
                    .and_then(JsonValue::as_str)
                    .is_some_and(|d| d.starts_with("EISDIR: "))
        }),
        "{rows:?}"
    );
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

/// The files-lane manifest blob of the checkpoint `main` names (hash +
/// path), for tests that sabotage the manifest itself rather than a content
/// blob.
#[test]
fn an_unreadable_lane_manifest_is_cannot_tell_on_both_legs() {
    // regression (the fold extended to verify): the manifest blob is
    // unreadable. The decode leg wraps the errno in `cas/object-unreadable`
    // (detail.code = EACCES) and the Q4 re-hash leg raises the bare errno;
    // BOTH must classify cannot-tell — a typed wrapper must never smuggle an
    // I/O condition into a damage verdict.
    let store_copy = fixture_copy("single-files", "manifest-eacces");
    let (_hash, manifest) = manifest_blob(&store_copy);
    #[cfg(windows)]
    let held = {
        use std::os::windows::fs::OpenOptionsExt;
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&manifest)
            .expect("hold the manifest open exclusively");
        assert!(std::fs::read(&manifest).is_err());
        held
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&manifest, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        if std::fs::read(&manifest).is_ok() {
            eprintln!(
                "SKIP-LOUD: running with a uid that ignores file modes; cannot-tell rows not exercised"
            );
            let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
            return;
        }
    }

    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, true, || 0.0).expect("verify");
    assert_eq!(state_of(&verdict), VERIFY_CANNOT_TELL);
    let rows = findings(&verdict);
    assert!(
        rows.iter().any(|row| {
            field(row, "q").and_then(JsonValue::as_str) == Some("lane-manifest-decodes")
                && field(row, "state").and_then(JsonValue::as_str) == Some(VERIFY_CANNOT_TELL)
                && field(row, "detail")
                    .and_then(JsonValue::as_str)
                    .is_some_and(|d| d.starts_with("cas/object-unreadable: "))
        }),
        "the decode leg classifies on the carried errno: {rows:?}"
    );
    assert!(
        rows.iter().any(|row| {
            field(row, "q").and_then(JsonValue::as_str) == Some("object-verifies")
                && field(row, "state").and_then(JsonValue::as_str) == Some(VERIFY_CANNOT_TELL)
                && field(row, "detail")
                    .and_then(JsonValue::as_str)
                    .is_some_and(|d| d.starts_with("EACCES: "))
        }),
        "the re-hash leg names the manifest blob itself: {rows:?}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&manifest, std::fs::Permissions::from_mode(0o644))
            .expect("chmod back");
    }
    #[cfg(windows)]
    drop(held);
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

#[test]
fn a_directory_at_the_manifest_address_is_cannot_tell_on_both_legs() {
    // regression, second shape: a directory where the manifest blob
    // belongs. The decode leg's read fails EISDIR, wrapped
    // `cas/object-unreadable` (detail.code = EISDIR); the re-hash leg
    // refuses fs/type-mismatch(directory) and is mapped onto the EISDIR
    // row. Both legs are I/O conditions: cannot-tell, never damage.
    let store_copy = fixture_copy("single-files", "manifest-eisdir");
    let (_hash, manifest) = manifest_blob(&store_copy);
    std::fs::remove_file(&manifest).expect("remove manifest blob");
    std::fs::create_dir_all(&manifest).expect("directory in its place");

    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, true, || 0.0).expect("verify");
    assert_eq!(state_of(&verdict), VERIFY_CANNOT_TELL);
    let rows = findings(&verdict);
    assert!(
        rows.iter().any(|row| {
            field(row, "q").and_then(JsonValue::as_str) == Some("lane-manifest-decodes")
                && field(row, "state").and_then(JsonValue::as_str) == Some(VERIFY_CANNOT_TELL)
                && field(row, "detail")
                    .and_then(JsonValue::as_str)
                    .is_some_and(|d| d.starts_with("cas/object-unreadable: "))
        }),
        "the decode leg classifies on the carried EISDIR: {rows:?}"
    );
    assert!(
        rows.iter().any(|row| {
            field(row, "q").and_then(JsonValue::as_str) == Some("object-verifies")
                && field(row, "state").and_then(JsonValue::as_str) == Some(VERIFY_CANNOT_TELL)
                && field(row, "detail")
                    .and_then(JsonValue::as_str)
                    .is_some_and(|d| d.starts_with("EISDIR: "))
        }),
        "the re-hash leg is the EISDIR row: {rows:?}"
    );
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

/// Findings about `name`, as (question, state, detail).
fn about(verdict: &JsonValue, name: &str) -> Vec<(String, String, String)> {
    let text = |row: &JsonValue, key| {
        field(row, key)
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_string()
    };
    findings(verdict)
        .iter()
        .filter(|row| {
            checkpoint_format::stringify_json(row)
                .expect("row")
                .contains(name)
        })
        .map(|row| (text(row, "q"), text(row, "state"), text(row, "detail")))
        .collect()
}

#[test]
fn corrupt_and_truncated_blobs_are_damaged_with_the_actual_hash_named() {
    type Mutation = (&'static str, fn(&mut Vec<u8>));
    let mutations: [Mutation; 2] = [
        ("corrupt", |bytes| bytes[0] ^= 0xFF),
        ("truncated", |bytes| bytes.truncate(bytes.len() / 2)),
    ];
    for (tag, mutate) in mutations {
        let store_copy = fixture_copy("single-files", tag);
        let (hash, blob) = first_blob(&store_copy);
        let mut bytes = std::fs::read(&blob).expect("blob");
        mutate(&mut bytes);
        std::fs::write(&blob, &bytes).expect("rewrite blob");
        let verdict = verify_store(&StoreReader::new(&store_copy), true, || 0.0).expect("verify");
        assert_eq!(state_of(&verdict), VERIFY_DAMAGED, "{tag}");
        let actual = checkpoint_format::sha256_hex(&bytes);
        let rows = about(&verdict, &hash);
        assert!(
            rows.iter()
                .any(|(_, state, detail)| state == VERIFY_DAMAGED && detail.contains(&actual[..12])),
            "{tag}: {rows:?}"
        );
        let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
    }
}

#[test]
fn a_truncated_record_is_damaged_and_an_oversized_one_is_cannot_tell() {
    for (tag, want) in [
        ("truncated-record", VERIFY_DAMAGED),
        ("big-record", VERIFY_CANNOT_TELL),
    ] {
        let store_copy = fixture_copy("single-files", tag);
        let head = std::fs::read_to_string(store_copy.join("heads/main.json")).expect("head");
        let head = checkpoint_format::parse_json(&head).expect("head parses");
        let tip = field(&head, "checkpoint_id")
            .and_then(JsonValue::as_str)
            .expect("tip")
            .to_string();
        let path = store_copy
            .join("records")
            .join(&tip[..2])
            .join(format!("{tip}.json"));
        let mut bytes = std::fs::read(&path).expect("record");
        if want == VERIFY_DAMAGED {
            bytes.truncate(bytes.len() / 2);
        } else {
            // Past the 4 MiB record budget: a statement about our limit.
            bytes.resize(4 * 1024 * 1024 + 1, b' ');
        }
        std::fs::write(&path, bytes).expect("rewrite record");
        let verdict = verify_store(&StoreReader::new(&store_copy), true, || 0.0).expect("verify");
        assert_eq!(state_of(&verdict), want, "{tag}: {:?}", findings(&verdict));
        let rows = about(&verdict, &tip);
        if want == VERIFY_CANNOT_TELL {
            assert!(
                rows.iter()
                    .any(|(_, _, detail)| detail.contains("CHECKPOINT_RS_BUDGET_OVERRIDES")),
                "{rows:?}"
            );
        }
        let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
    }
}

#[test]
fn an_oversized_head_is_cannot_tell_never_damaged() {
    // regression: a head past the read budget refuses
    // fs/budget-exceeded — honesty about OUR self-chosen limit on read
    // (FS-THREAT-MODEL §8 B2/B3), not corruption. A head that large reads and parses
    // fine, so the verdict must not be damaged. Since the
    // calibration the HEAD budget is 2 MiB (corpus max 406 B
    // x 4096), so the pad must cross THAT line; a
    // 2 MiB head-class member reads intact, which is exactly why the
    // verdict must be cannot-tell (plus the override hint), never damaged.
    let store_copy = fixture_copy("single-files", "big-head");
    let head_path = store_copy.join("heads").join("main.json");
    let text = std::fs::read_to_string(&head_path).expect("head");
    let mut head = checkpoint_format::parse_json(&text).expect("head parses");
    let JsonValue::Object(head_object) = &mut head else {
        panic!("a head file is an object");
    };
    head_object.set("padding", JsonValue::from("x".repeat(2 * 1024 * 1024)));
    let text = checkpoint_format::stringify_json(&head).expect("head serializes");
    assert!(
        text.len() > 2 * 1024 * 1024,
        "the padded head really is over the calibrated budget"
    );
    std::fs::write(&head_path, text).expect("rewrite head");

    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, true, || 0.0).expect("verify");
    assert_eq!(state_of(&verdict), VERIFY_CANNOT_TELL);
    let rows = findings(&verdict);
    assert!(
        rows.iter().any(|row| {
            field(row, "q").and_then(JsonValue::as_str) == Some("head-file-readable")
                && field(row, "state").and_then(JsonValue::as_str) == Some(VERIFY_CANNOT_TELL)
                && field(row, "detail")
                    .and_then(JsonValue::as_str)
                    .is_some_and(|d| d.starts_with("fs/budget-exceeded: "))
        }),
        "the over-budget head is a cannot-tell row: {rows:?}"
    );
    assert!(
        !rows
            .iter()
            .any(|row| field(row, "state").and_then(JsonValue::as_str) == Some(VERIFY_DAMAGED)),
        "a budget breach is never damage: {rows:?}"
    );
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

/// H129: a valid record copied over another record's file is self-consistent
/// (both hashes verify), so a read that checks only self-consistency serves
/// the tip's record under the parent's name and verify — which takes the ids
/// from filenames — calls the parent INTACT. The file is not the record its
/// name says: DAMAGED, on the record row for the name.
#[test]
fn a_record_filed_under_another_records_id_is_damaged_not_intact() {
    let store_copy = fixture_copy("diff-and-fork", "misfiled-record");
    let (tip, parent) = tip_and_parent(&store_copy);
    let path_of = |id: &str| {
        store_copy
            .join("records")
            .join(&id[..2])
            .join(format!("{id}.json"))
    };
    std::fs::copy(path_of(&tip), path_of(&parent)).expect("copy tip over parent");

    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, true, || 0.0).expect("verify");
    assert_eq!(state_of(&verdict), VERIFY_DAMAGED);
    let rows = findings(&verdict);
    assert!(
        rows.iter().any(|row| {
            field(row, "q").and_then(JsonValue::as_str) == Some("record-verifies")
                && field(row, "id").and_then(JsonValue::as_str) == Some(parent.as_str())
                && field(row, "state").and_then(JsonValue::as_str) == Some(VERIFY_DAMAGED)
                && field(row, "detail")
                    .and_then(JsonValue::as_str)
                    .is_some_and(|d| d.starts_with("record/misfiled: "))
        }),
        "the misfiled record is a damaged record row: {rows:?}"
    );
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

#[test]
fn garbage_current_head_is_damaged_naming_the_file() {
    let store_copy = fixture_copy("single-files", "bad-current-head");
    let current_path = store_copy.join("current-head.json");
    let store = StoreReader::new(&store_copy);

    // Absent current-head.json is fine (healthy store, zero findings).
    std::fs::remove_file(&current_path).expect("remove current-head.json");
    let absent = verify_store(&store, true, || 0.0).expect("verify");
    assert_eq!(state_of(&absent), VERIFY_INTACT, "{absent:?}");
    assert!(findings(&absent).is_empty(), "{absent:?}");

    // Malformed JSON, wrong shape, and invalid UTF-8 are all DAMAGED naming the file.
    for (label, bytes, expected_code) in [
        ("malformed", b"{not json".as_slice(), "json/malformed: "),
        ("bad-shape", b"{}".as_slice(), "head/bad-shape: "),
        ("invalid-utf8", &[0xff][..], "json/invalid-utf8: "),
    ] {
        std::fs::write(&current_path, bytes).expect("write current-head.json");
        let verdict = verify_store(&store, true, || 0.0).expect("verify");
        assert_eq!(state_of(&verdict), VERIFY_DAMAGED, "{label}: {verdict:?}");
        let rows = findings(&verdict);
        assert!(
            rows.iter().any(|row| {
                field(row, "q").and_then(JsonValue::as_str) == Some("current-head-readable")
                    && field(row, "id").and_then(JsonValue::as_str) == Some("current-head.json")
                    && field(row, "state").and_then(JsonValue::as_str) == Some(VERIFY_DAMAGED)
                    && field(row, "detail")
                        .and_then(JsonValue::as_str)
                        .is_some_and(|d| {
                            d.starts_with(expected_code) && d.contains("current-head.json")
                        })
            }),
            "{label}: expected damaged current-head-readable row naming current-head.json: {rows:?}"
        );
    }

    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

#[test]
fn unreadable_current_head_is_cannot_tell_not_damaged() {
    let store_copy = fixture_copy("single-files", "unreadable-current-head");
    let current_path = store_copy.join("current-head.json");
    let store = StoreReader::new(&store_copy);

    // Budget breach (portable across every OS and privilege level): CANNOT TELL.
    let huge = format!(
        "{{\"name\":\"main\",\"pad\":\"{}\"}}",
        "x".repeat(300 * 1024)
    );
    let original = std::fs::read(&current_path).expect("read original");
    std::fs::write(&current_path, huge).expect("write oversized current-head.json");
    let over = verify_store(&store, true, || 0.0).expect("verify");
    assert_eq!(state_of(&over), VERIFY_CANNOT_TELL, "{over:?}");
    let over_rows = findings(&over);
    assert!(
        over_rows.iter().any(|row| {
            field(row, "q").and_then(JsonValue::as_str) == Some("current-head-readable")
                && field(row, "id").and_then(JsonValue::as_str) == Some("current-head.json")
                && field(row, "state").and_then(JsonValue::as_str) == Some(VERIFY_CANNOT_TELL)
        }),
        "oversized current-head.json must be cannot-tell: {over_rows:?}"
    );
    assert!(
        over_rows
            .iter()
            .all(|row| field(row, "state").and_then(JsonValue::as_str) != Some(VERIFY_DAMAGED)),
        "budget breach must never be damaged: {over_rows:?}"
    );
    std::fs::write(&current_path, &original).expect("restore current-head.json");

    // I/O read denial: mode 000 on Unix, exclusive non-shared open on Windows.
    #[cfg(unix)]
    struct RestoreMode(std::path::PathBuf);
    #[cfg(unix)]
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o644));
        }
    }
    #[cfg(unix)]
    let _restore = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&current_path, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");
        RestoreMode(current_path.clone())
    };
    #[cfg(windows)]
    let _held = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&current_path)
            .expect("hold current-head.json exclusively")
    };

    if std::fs::read(&current_path).is_ok() {
        eprintln!("SKIP-LOUD: current-head.json remained readable (e.g. root / CAP_DAC_OVERRIDE)");
        let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
        return;
    }

    let verdict = verify_store(&store, true, || 0.0).expect("verify");
    assert_eq!(state_of(&verdict), VERIFY_CANNOT_TELL, "{verdict:?}");
    let rows = findings(&verdict);
    assert!(
        rows.iter().any(|row| {
            field(row, "q").and_then(JsonValue::as_str) == Some("current-head-readable")
                && field(row, "id").and_then(JsonValue::as_str) == Some("current-head.json")
                && field(row, "state").and_then(JsonValue::as_str) == Some(VERIFY_CANNOT_TELL)
        }),
        "unreadable current-head.json must be cannot-tell: {rows:?}"
    );
    assert!(
        rows.iter()
            .all(|row| field(row, "state").and_then(JsonValue::as_str) != Some(VERIFY_DAMAGED)),
        "unreadable current-head.json must never be damaged: {rows:?}"
    );

    #[cfg(windows)]
    drop(_held);
    #[cfg(unix)]
    drop(_restore);
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

/// When `objects/pack/` itself cannot be listed, every pack is unread, so a
/// blob that is not found loose may still be in one: cannot tell, never
/// damaged.
#[cfg(unix)]
#[test]
fn an_unlistable_pack_folder_makes_a_missing_loose_blob_cannot_tell() {
    use std::os::unix::fs::PermissionsExt;
    let store_copy = fixture_copy("single-files", "pack-dir-eacces");
    if std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .is_some_and(|uid| uid.trim() == "0")
    {
        eprintln!("SKIP-LOUD: running as root, chmod-based denial is ineffective");
        let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
        return;
    }
    let (_hash, blob) = first_blob(&store_copy);
    std::fs::remove_file(&blob).expect("remove the loose blob");
    let pack_dir = store_copy.join("objects").join("pack");
    std::fs::create_dir_all(&pack_dir).expect("pack dir");
    std::fs::set_permissions(&pack_dir, std::fs::Permissions::from_mode(0o000)).expect("chmod");

    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, true, || 0.0).expect("verify");
    std::fs::set_permissions(&pack_dir, std::fs::Permissions::from_mode(0o755))
        .expect("chmod back");

    assert_eq!(
        state_of(&verdict),
        VERIFY_CANNOT_TELL,
        "{:?}",
        findings(&verdict)
    );
    let rows = findings(&verdict);
    assert!(
        rows.iter().any(|row| {
            field(row, "q").and_then(JsonValue::as_str) == Some("packs-enumerable")
                && field(row, "state").and_then(JsonValue::as_str) == Some(VERIFY_CANNOT_TELL)
        }),
        "a cannot-tell row for the pack folder: {rows:?}"
    );
    assert!(
        !rows
            .iter()
            .any(|row| field(row, "state").and_then(JsonValue::as_str) == Some(VERIFY_DAMAGED)),
        "nothing is called damaged: {rows:?}"
    );
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

#[test]
fn a_future_head_schema_is_reported_separately_from_damage() {
    let root = fixture_copy("single-files", "head-schema");
    let path = root.join("heads/main.json");
    let mut head = checkpoint_format::parse_json_bytes(&std::fs::read(&path).unwrap())
        .unwrap()
        .into_object()
        .unwrap();
    head.set("schema_version", JsonValue::from("99.0"));
    std::fs::write(
        &path,
        checkpoint_format::canonicalize(&JsonValue::Object(head)).unwrap(),
    )
    .unwrap();
    let verdict = verify_store(&StoreReader::new(&root), true, || 0.0).unwrap();
    assert_eq!(state_of(&verdict), "unknown-schema");
    let row = &findings(&verdict)[0];
    assert_eq!(
        field(row, "code").and_then(JsonValue::as_str),
        Some("head/unknown-schema-major")
    );
    assert_eq!(field(row, "id").and_then(JsonValue::as_str), Some("main"));

    std::fs::write(path, b"{").unwrap();
    let verdict = verify_store(&StoreReader::new(&root), true, || 0.0).unwrap();
    assert_eq!(state_of(&verdict), VERIFY_DAMAGED);
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn malformed_head_versions_are_damaged_and_the_tip_is_still_checked() {
    let root = fixture_copy("single-files", "bad-head-versions");
    let path = root.join("heads/main.json");
    for version in [
        "null",
        r#""corrupt""#,
        r#""""#,
        "false",
        "0",
        r#""0.0""#,
        r#""02.0""#,
        r#""01.0""#,
        r#""1.00""#,
        r#""99999999999999999999.0""#,
    ] {
        std::fs::write(&path, format!(r#"{{"schema_version":{version}}}"#)).unwrap();
        let report = verify_store(&StoreReader::new(&root), true, || 0.0).unwrap();
        assert_eq!(state_of(&report), VERIFY_DAMAGED, "{version}: {report:?}");
        let rows = findings(&report);
        for question in ["head-schema-supported", "head-names-a-checkpoint"] {
            assert!(
                rows.iter().any(|row| {
                    field(row, "q").and_then(JsonValue::as_str) == Some(question)
                        && field(row, "state").and_then(JsonValue::as_str) == Some(VERIFY_DAMAGED)
                }),
                "{version}: {rows:?}"
            );
        }
    }
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn damaged_records_outrank_well_formed_future_records() {
    let root = fixture_copy("single-files", "record-versions");
    let record_path = |id: &str| {
        root.join("records")
            .join(&id[..2])
            .join(format!("{id}.json"))
    };
    let future = record_path(&"f".repeat(64));
    std::fs::create_dir_all(future.parent().unwrap()).unwrap();
    std::fs::write(future, r#"{"schema_version":"2.1"}"#).unwrap();
    let store = StoreReader::new(&root);
    let report = verify_store(&store, true, || 0.0).unwrap();
    assert_eq!(state_of(&report), "unknown-schema", "{report:?}");

    let damaged = record_path(&"e".repeat(64));
    std::fs::create_dir_all(damaged.parent().unwrap()).unwrap();
    for content in [
        "[1,2]",
        "null",
        "42",
        "{}",
        r#"{"schema_version":null}"#,
        r#"{"schema_version":"corrupt"}"#,
        r#"{"schema_version":"0.0"}"#,
        r#"{"schema_version":"-1"}"#,
        r#"{"schema_version":0}"#,
        r#"{"schema_version":[2]}"#,
        r#"{"schema_version":"2garbage.0"}"#,
        r#"{"schema_version":"02.0"}"#,
        r#"{"schema_version":"2.00"}"#,
        r#"{"schema_version":"99999999999999999999.0"}"#,
        r#"{"schema_version":"2.99999999999999999999"}"#,
    ] {
        std::fs::write(&damaged, content).unwrap();
        let report = verify_store(&store, true, || 0.0).unwrap();
        assert_eq!(state_of(&report), VERIFY_DAMAGED, "{content}: {report:?}");
        for (id, state) in [
            ("e".repeat(64), VERIFY_DAMAGED),
            ("f".repeat(64), "unknown-schema"),
        ] {
            assert!(
                findings(&report).iter().any(|row| {
                    field(row, "id").and_then(JsonValue::as_str) == Some(id.as_str())
                        && field(row, "state").and_then(JsonValue::as_str) == Some(state)
                }),
                "{content}: {report:?}"
            );
        }
    }
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn direct_verify_differentiates_unsupported_and_damaged_store_configs() {
    let root = fixture_copy("single-files", "store-schema");
    let path = root.join("store.json");
    let mut config = checkpoint_format::parse_json_bytes(&std::fs::read(&path).unwrap())
        .unwrap()
        .into_object()
        .unwrap();
    config.set("schema_version", JsonValue::from("99.0"));
    std::fs::write(
        &path,
        checkpoint_format::canonicalize(&JsonValue::Object(config)).unwrap(),
    )
    .unwrap();
    let error = verify_store(&StoreReader::new(&root), true, || 0.0).unwrap_err();
    assert_eq!(error.code_string(), "store/unknown-schema-major");

    std::fs::write(path, b"{").unwrap();
    let error = verify_store(&StoreReader::new(&root), true, || 0.0).unwrap_err();
    assert_eq!(error.code_string(), "store/config-unreadable");
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[test]
fn sealed_values_are_verified_with_their_manifest_in_one_of_several_packs() {
    let root = fixture_copy("full-lanes", "packed-sealed");
    let pack_dir = root.join("objects/pack");
    // The fixture is a 1.x store. Upgrade the config as a real pack writer does.
    let config_path = root.join("store.json");
    let mut config = checkpoint_format::parse_json_bytes(&std::fs::read(&config_path).unwrap())
        .unwrap()
        .into_object()
        .unwrap();
    config.remove("integrity");
    config.set("schema_version", JsonValue::from("2.0"));
    let integrity = checkpoint_format::hash_canonical(&JsonValue::Object(config.clone())).unwrap();
    config.set("integrity", JsonValue::from(integrity));
    std::fs::write(
        config_path,
        checkpoint_format::canonicalize(&JsonValue::Object(config)).unwrap(),
    )
    .unwrap();
    let blobs: Vec<_> = std::fs::read_dir(root.join("objects"))
        .unwrap()
        .flat_map(|shard| std::fs::read_dir(shard.unwrap().path()).unwrap())
        .map(|entry| entry.unwrap().path())
        .collect();
    assert!(blobs.len() > 1);
    std::fs::create_dir(&pack_dir).unwrap();
    for blob in &blobs {
        let bytes = std::fs::read(blob).unwrap();
        let (pack, name) = checkpoint_cas::pack::encode_pack(&[(&bytes, 0)]);
        std::fs::write(pack_dir.join(format!("{name}.pack")), pack).unwrap();
        std::fs::remove_file(blob).unwrap();
    }
    let store = StoreReader::new(&root);
    let verdict = verify_store(&store, true, || 0.0).unwrap();
    sealed_finding(&verdict);
    assert_eq!(
        field(field(&verdict, "packs").unwrap(), "count").and_then(JsonValue::as_int),
        Some(blobs.len() as i64)
    );
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}
