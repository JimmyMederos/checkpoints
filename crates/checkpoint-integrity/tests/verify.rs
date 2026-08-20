//! Hostile and doctrine-regression tests for `verify`, over writable
//! tempdir LOOKALIKES of the conformance fixtures (the corpus itself is
//! never written — always copied first).

use std::path::{Path, PathBuf};

use checkpoint_format::JsonValue;
use checkpoint_history::store::StoreReader;
use checkpoint_integrity::envelope::StaticKeyProvider;
use checkpoint_integrity::verify::{
    verify_store, VERIFY_CANNOT_TELL, VERIFY_DAMAGED, VERIFY_INTACT,
};

fn corpus_fixtures() -> Option<PathBuf> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("checkpoint-conformance")
        .join("fixtures");
    dir.is_dir().then_some(dir)
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("mkdir");
    for entry in std::fs::read_dir(from).expect("readdir") {
        let entry = entry.expect("entry");
        let dest = to.join(entry.file_name());
        if entry.file_type().expect("file_type").is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), &dest).expect("copy");
        }
    }
}

fn fixture_copy(fixture: &str, tag: &str) -> Option<PathBuf> {
    let fixtures = corpus_fixtures()?;
    let dir = std::env::temp_dir().join(format!(
        "checkpoint-integrity-test-{}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let dest = dir.join("store");
    copy_dir(&fixtures.join(fixture), &dest);
    Some(dest)
}

fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

fn state_of(verdict: &JsonValue) -> &str {
    field(verdict, "state")
        .and_then(JsonValue::as_str)
        .expect("state")
}

fn findings(verdict: &JsonValue) -> &[JsonValue] {
    field(verdict, "findings")
        .and_then(JsonValue::as_array)
        .expect("findings")
}

/// The first content blob in the store (name = hash), for damage tests.
fn first_blob(store_root: &Path) -> (String, PathBuf) {
    let objects = store_root.join("objects");
    let shard = std::fs::read_dir(&objects)
        .expect("objects")
        .map(|e| e.expect("shard").file_name())
        .find(|name| name.to_string_lossy().len() == 2)
        .expect("a shard");
    let shard_dir = objects.join(&shard);
    let hash = std::fs::read_dir(&shard_dir)
        .expect("shard dir")
        .map(|e| e.expect("blob").file_name())
        .find(|name| name.to_string_lossy().len() == 64)
        .expect("a blob");
    let hash = hash.to_string_lossy().into_owned();
    let path = shard_dir.join(&hash);
    (hash, path)
}

#[test]
fn keyless_sealed_values_are_cannot_tell_not_damaged() {
    // CL-1 regression (DOCTRINE-2026-08-20 item 1): a key this run was NOT
    // GIVEN (provider answers null → env/key-missing) is cannot-tell. The
    // frozen JS reports DAMAGED here because it checks the dead codes
    // env/unknown-key[-version]; doctrine overrules.
    let Some(store_copy) = fixture_copy("full-lanes", "keyless") else {
        eprintln!("SKIP-LOUD: corpus fixtures absent");
        return;
    };
    let store = StoreReader::new(&store_copy);
    let wrong_id = StaticKeyProvider::new().insert("some-other-key", "1", &[0x03; 32]);
    let verdict = verify_store(&store, Some(&wrong_id), true, || 0.0).expect("verify");
    assert_eq!(state_of(&verdict), VERIFY_CANNOT_TELL);
    let rows = findings(&verdict);
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(
        field(row, "q").and_then(JsonValue::as_str),
        Some("sealed-entries-open")
    );
    assert_eq!(
        field(row, "state").and_then(JsonValue::as_str),
        Some(VERIFY_CANNOT_TELL)
    );
    assert_eq!(
        field(row, "detail").and_then(JsonValue::as_str),
        Some(
            "sealed with a key this run was not given (env/unopenable-entries), so nothing is being claimed about those values"
        )
    );
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

#[test]
fn wrong_key_is_damage_not_cannot_tell() {
    // A key that IS given but cannot authenticate is a statement about the
    // bytes: env/authentication-failed → damaged (three-state honesty cuts
    // both ways).
    let Some(store_copy) = fixture_copy("full-lanes", "wrongkey") else {
        eprintln!("SKIP-LOUD: corpus fixtures absent");
        return;
    };
    let store = StoreReader::new(&store_copy);
    let wrong_key = StaticKeyProvider::new().insert("conformance-key", "1", &[0x04; 32]);
    let verdict = verify_store(&store, Some(&wrong_key), true, || 0.0).expect("verify");
    assert_eq!(state_of(&verdict), VERIFY_DAMAGED);
    let rows = findings(&verdict);
    assert_eq!(rows.len(), 1);
    let detail = field(&rows[0], "detail")
        .and_then(JsonValue::as_str)
        .expect("detail");
    assert!(
        detail.starts_with("env/unopenable-entries: "),
        "damaged sealed rows carry reason(error): {detail}"
    );
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

#[test]
fn unreadable_object_is_cannot_tell_never_damage() {
    let Some(store_copy) = fixture_copy("single-files", "eacces") else {
        eprintln!("SKIP-LOUD: corpus fixtures absent");
        return;
    };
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
    let mut perms = std::fs::metadata(&blob).expect("meta").permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o000);
    }
    std::fs::set_permissions(&blob, perms).expect("chmod");

    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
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
    let mut perms = std::fs::metadata(&blob).expect("meta").permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o644);
    }
    std::fs::set_permissions(&blob, perms).expect("chmod back");
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

#[test]
fn quarantined_bytes_are_named_not_a_mystery() {
    let Some(store_copy) = fixture_copy("single-files", "quar") else {
        eprintln!("SKIP-LOUD: corpus fixtures absent");
        return;
    };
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

#[test]
fn sweep_receipts_make_a_missing_object_retired_not_damage() {
    let Some(store_copy) = fixture_copy("single-files", "retired") else {
        eprintln!("SKIP-LOUD: corpus fixtures absent");
        return;
    };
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
    let Some(store_copy) = fixture_copy("single-files", "planned") else {
        eprintln!("SKIP-LOUD: corpus fixtures absent");
        return;
    };
    let (hash, blob) = first_blob(&store_copy);
    std::fs::remove_file(&blob).expect("remove blob");
    let run = store_copy.join("gc").join("r1");
    std::fs::create_dir_all(&run).expect("run dir");
    std::fs::write(
        run.join("decisions.jsonl"),
        format!("{{\"kind\":\"blob\",\"id\":\"{hash}\",\"verdict\":\"collectable\"}}\n"),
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
fn torn_receipt_lines_are_skipped_wherever_they_sit() {
    // Ambiguity #54: readRows skips an unparseable line ANYWHERE in the
    // file; the rows around the tear are still evidence.
    let Some(store_copy) = fixture_copy("single-files", "torn-receipt") else {
        eprintln!("SKIP-LOUD: corpus fixtures absent");
        return;
    };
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
    assert_eq!(
        state_of(&verdict),
        VERIFY_INTACT,
        "the tear must not hide the retirement"
    );
    let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
}

#[test]
fn quick_can_never_say_intact_and_lists_no_rows() {
    let Some(store_copy) = fixture_copy("single-files", "quick") else {
        eprintln!("SKIP-LOUD: corpus fixtures absent");
        return;
    };
    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, None, false, || 0.0).expect("verify");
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
    let Some(store_copy) = fixture_copy("single-files", "quickgone") else {
        eprintln!("SKIP-LOUD: corpus fixtures absent");
        return;
    };
    let (_hash, blob) = first_blob(&store_copy);
    std::fs::remove_file(&blob).expect("remove blob");
    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, None, false, || 0.0).expect("verify");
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
    let Some(store_copy) = fixture_copy("single-files", "journal-tail") else {
        eprintln!("SKIP-LOUD: corpus fixtures absent");
        return;
    };
    // Torn FINAL line: a crash artifact, tolerated (the entries before it
    // are still history).
    let journal = store_copy.join("journal.jsonl");
    let original = std::fs::read_to_string(&journal).expect("journal");
    std::fs::write(&journal, format!("{original}{{\"seq\": 99, \"ts\": \"2026"))
        .expect("tear tail");
    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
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
    let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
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
    // The JS open()+read() fails EISDIR (a CANNOT_TELL_CODE); RootedDir
    // refuses fs/type-mismatch — verify maps the verdict back (crate docs).
    let Some(store_copy) = fixture_copy("single-files", "eisdir") else {
        eprintln!("SKIP-LOUD: corpus fixtures absent");
        return;
    };
    let (_hash, blob) = first_blob(&store_copy);
    std::fs::remove_file(&blob).expect("remove blob");
    std::fs::create_dir_all(&blob).expect("directory in its place");
    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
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
