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

fn corpus_fixtures() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("checkpoint-conformance")
        .join("fixtures");
    assert!(
        dir.is_dir(),
        "checkpoint-conformance fixtures dir not found next to the workspace: {}",
        dir.display()
    );
    dir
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

fn fixture_copy(fixture: &str, tag: &str) -> PathBuf {
    let fixtures = corpus_fixtures();
    let dir = std::env::temp_dir().join(format!(
        "checkpoint-integrity-test-{}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let dest = dir.join("store");
    copy_dir(&fixtures.join(fixture), &dest);
    dest
}

/// Leave no live root: no head, no current head, no journal. Records stay,
/// but nothing the collector would keep reaches them, so an object only they
/// name is genuinely retirable. (A receipt alone never retires an object that
/// a head still reaches; `a_live_record_outranks_the_receipts` pins that.)
fn drop_every_live_root(store_root: &Path) {
    for entry in std::fs::read_dir(store_root.join("heads")).expect("heads") {
        std::fs::remove_file(entry.expect("head").path()).expect("remove head");
    }
    let _ = std::fs::remove_file(store_root.join("current-head.json"));
    let _ = std::fs::remove_file(store_root.join("journal.jsonl"));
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

/// The first CONTENT blob in the store (name = hash), for damage tests.
/// Never the lane manifest: readdir order is the filesystem's choice, and a
/// pick that lands on the manifest breaks the manifest-decode leg instead,
/// masking the row under test (observed: the same fixture copies in a
/// different readdir order on /tmp and this test picked the manifest).
fn first_blob(store_root: &Path) -> (String, PathBuf) {
    let (_manifest_hash, manifest_path) = manifest_blob(store_root);
    let objects = store_root.join("objects");
    for shard in std::fs::read_dir(&objects).expect("objects") {
        let shard = shard.expect("shard").file_name();
        if shard.to_string_lossy().len() != 2 {
            continue;
        }
        let shard_dir = objects.join(&shard);
        for entry in std::fs::read_dir(&shard_dir).expect("shard dir") {
            let name = entry.expect("blob").file_name();
            if name.to_string_lossy().len() != 64 {
                continue;
            }
            let path = shard_dir.join(&name);
            if path != manifest_path {
                return (name.to_string_lossy().into_owned(), path);
            }
        }
    }
    panic!("a content blob")
}

#[test]
fn keyless_sealed_values_are_cannot_tell_not_damaged() {
    // regression: a key this run was NOT
    // GIVEN (provider answers null → env/key-missing) is cannot-tell, never
    // damage.
    let store_copy = fixture_copy("full-lanes", "keyless");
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
    let store_copy = fixture_copy("full-lanes", "wrongkey");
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

/// The tip's record id and its parent's, from the fixture's own files.
fn tip_and_parent(store_root: &Path) -> (String, String) {
    let head = std::fs::read_to_string(store_root.join("heads").join("main.json")).expect("head");
    let head = checkpoint_format::parse_json(&head).expect("head json");
    let tip = field(&head, "checkpoint_id")
        .and_then(JsonValue::as_str)
        .expect("tip")
        .to_string();
    let record = std::fs::read_to_string(
        store_root
            .join("records")
            .join(&tip[..2])
            .join(format!("{tip}.json")),
    )
    .expect("tip record");
    let record = checkpoint_format::parse_json(&record).expect("record json");
    let parent = field(&record, "parents")
        .and_then(JsonValue::as_array)
        .and_then(|parents| parents.first())
        .and_then(JsonValue::as_str)
        .expect("the fixture's tip has a parent")
        .to_string();
    (tip, parent)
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
fn quick_can_never_say_intact_and_lists_no_rows() {
    let store_copy = fixture_copy("single-files", "quick");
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
    let store_copy = fixture_copy("single-files", "quickgone");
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
    let store_copy = fixture_copy("single-files", "journal-tail");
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
    // open()+read() of a directory fails EISDIR (a CANNOT_TELL_CODE); RootedDir
    // refuses fs/type-mismatch — verify maps the verdict back (crate docs).
    let store_copy = fixture_copy("single-files", "eisdir");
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

/// The files-lane manifest blob of the checkpoint `main` names (hash +
/// path), for tests that sabotage the manifest itself rather than a content
/// blob.
fn manifest_blob(store_root: &Path) -> (String, PathBuf) {
    let head_text =
        std::fs::read_to_string(store_root.join("heads").join("main.json")).expect("head");
    let head = checkpoint_format::parse_json(&head_text).expect("head parses");
    let id = field(&head, "checkpoint_id")
        .and_then(JsonValue::as_str)
        .expect("checkpoint_id");
    let record_text = std::fs::read_to_string(
        store_root
            .join("records")
            .join(&id[..2])
            .join(format!("{id}.json")),
    )
    .expect("record");
    let record = checkpoint_format::parse_json(&record_text).expect("record parses");
    let hash = field(&record, "lanes")
        .and_then(|lanes| field(lanes, "files"))
        .and_then(|files| field(files, "manifest_hash"))
        .and_then(JsonValue::as_str)
        .expect("files lane manifest_hash")
        .to_string();
    let path = store_root.join("objects").join(&hash[..2]).join(&hash);
    (hash, path)
}

#[test]
fn an_unreadable_lane_manifest_is_cannot_tell_on_both_legs() {
    // regression (the fold extended to verify): the manifest blob is
    // unreadable. The decode leg wraps the errno in `cas/object-unreadable`
    // (detail.code = EACCES) and the Q4 re-hash leg raises the bare errno;
    // BOTH must classify cannot-tell — a typed wrapper must never smuggle an
    // I/O condition into a damage verdict.
    let store_copy = fixture_copy("single-files", "manifest-eacces");
    let (_hash, manifest) = manifest_blob(&store_copy);
    #[cfg_attr(windows, allow(unused_mut))] // the mode mutation is unix-only (review F6)
    let mut perms = std::fs::metadata(&manifest).expect("meta").permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o000);
    }
    std::fs::set_permissions(&manifest, perms).expect("chmod");
    // chmod-based denial is a no-op for euid 0 — a genuine environment
    // limit (not a missing fixture): prove the sabotage did not bite, say
    // so, and stop rather than passing vacuously.
    if std::fs::read(&manifest).is_ok() {
        eprintln!(
            "SKIP-LOUD: running with a uid that ignores file modes; cannot-tell rows not exercised"
        );
        let _ = std::fs::remove_dir_all(store_copy.parent().expect("parent"));
        return;
    }

    let store = StoreReader::new(&store_copy);
    let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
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
    // Restore permissions so the tempdir can be cleaned.
    #[cfg_attr(windows, allow(unused_mut))] // the mode mutation is unix-only (review F6)
    let mut perms = std::fs::metadata(&manifest).expect("meta").permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o644);
    }
    std::fs::set_permissions(&manifest, perms).expect("chmod back");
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
    let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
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
    let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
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
    let verdict = verify_store(&store, None, true, || 0.0).expect("verify");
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
