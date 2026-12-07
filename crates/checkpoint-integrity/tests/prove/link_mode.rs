use std::path::{Path, PathBuf};

use checkpoint_format::records::{compute_id, compute_integrity};
use checkpoint_format::value::JsonObject;
use checkpoint_format::{canonicalize, sha256_hex, stamp_config, JsonValue};
use checkpoint_history::error::Error;
use checkpoint_history::store::StoreReader;
use checkpoint_integrity::prove::{
    prove_checkpoint, prove_checkpoint_for_testing, NOT_PROVED, PROVED,
};

use super::support::{field, plant_symlink, tempdir};

// ---------------------------------------------------------------------------
// Store minting for link/mode rehearsals (the conformance corpus captures
// zero links, so these drills build their own stores from checkpoint-format
// primitives — the same construction checkpoint-recover's tests use).
// ---------------------------------------------------------------------------

/// Write a store member into `root` (test-side plain fs; the verb under test
/// reads through containment).
fn write_member(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// Write a content blob; returns its hash.
fn write_blob(root: &Path, bytes: &[u8]) -> String {
    let hash = sha256_hex(bytes);
    write_member(root, &format!("objects/{}/{}", &hash[..2], hash), bytes);
    hash
}

/// A minimal store config (the `RecordStore.mint` pipeline's config half).
fn write_config(root: &Path) {
    let config = JsonObject::from([
        ("schema_version", JsonValue::from("1.0")),
        ("record_schema_version", JsonValue::from("1.0")),
        ("project_id", JsonValue::from("test/project")),
        ("root_id", JsonValue::from("test/root")),
        (
            "settings",
            JsonValue::Object(JsonObject::from([(
                "env_key_kdf",
                JsonValue::Object(JsonObject::from([
                    ("algorithm", JsonValue::from("scrypt")),
                    ("salt", JsonValue::from("AAAAAAAAAAAAAAAAAAAAAA==")),
                ])),
            )])),
        ),
    ]);
    let stamped = stamp_config(&config).expect("stamp config");
    let text = canonicalize(&JsonValue::Object(stamped)).expect("config canonicalizes");
    write_member(root, "store.json", text.as_bytes());
}

/// Mint a one-record store whose files-lane manifest carries exactly
/// `entries` (the caller writes any content blobs first). Prove reads head
/// → record → manifest; no journal is needed. Returns the record id.
fn mint_store_with_entries(root: &Path, entries: Vec<JsonObject>) -> String {
    write_config(root);
    let manifest = JsonValue::Object(JsonObject::from([
        ("lane", JsonValue::from("files")),
        ("codec_version", JsonValue::Int(1)),
        (
            "payload",
            JsonValue::Object(JsonObject::from([
                ("captured_at", JsonValue::from("2026-01-05T00:00:00.000Z")),
                (
                    "entries",
                    JsonValue::Array(entries.into_iter().map(JsonValue::Object).collect()),
                ),
                // The decode refuses a manifest with no capture-time ignore
                // set (`files/no-ignore-set`, lanes.rs); an empty pattern list
                // is a statement of authority, not an omission.
                (
                    "ignore",
                    JsonValue::Object(JsonObject::from([(
                        "patterns",
                        JsonValue::Array(Vec::new()),
                    )])),
                ),
            ])),
        ),
    ]));
    let manifest_bytes = canonicalize(&manifest).expect("manifest canonicalizes");
    let manifest_hash = sha256_hex(manifest_bytes.as_bytes());
    write_member(
        root,
        &format!("objects/{}/{}", &manifest_hash[..2], manifest_hash),
        manifest_bytes.as_bytes(),
    );

    let mut draft = JsonObject::from([
        ("schema_version", JsonValue::from("1.0")),
        ("project_id", JsonValue::from("test/project")),
        ("root_id", JsonValue::from("test/root")),
        (
            "producer",
            JsonValue::Object(JsonObject::from([
                ("app", JsonValue::from("checkpoint-integrity-test")),
                ("version", JsonValue::from("0.0.0")),
            ])),
        ),
        ("ts", JsonValue::from("2026-01-05T00:00:00.000Z")),
        ("parents", JsonValue::Array(Vec::new())),
        ("timeline_id", JsonValue::from("default")),
        (
            "lanes",
            JsonValue::Object(JsonObject::from([(
                "files",
                JsonValue::Object(JsonObject::from([
                    ("codec_version", JsonValue::Int(1)),
                    ("manifest_hash", JsonValue::from(manifest_hash)),
                ])),
            )])),
        ),
    ]);
    let id = compute_id(&draft).expect("record id");
    draft.set("id", JsonValue::from(id.as_str()));
    draft.set("short_serial", JsonValue::from(&id.as_str()[..8]));
    let integrity = compute_integrity(&draft).expect("record integrity");
    draft.set("integrity", JsonValue::from(integrity.as_str()));
    let text = canonicalize(&JsonValue::Object(draft)).expect("record canonicalizes");
    write_member(
        root,
        &format!("records/{}/{}.json", &id.as_str()[..2], id.as_str()),
        text.as_bytes(),
    );

    let head = JsonObject::from([
        ("name", JsonValue::from("main")),
        ("checkpoint_id", JsonValue::from(id.as_str())),
        ("promoted", JsonValue::Bool(false)),
        ("forked_from", JsonValue::Null),
        ("created_at", JsonValue::from("2026-01-05T00:00:00.000Z")),
        ("updated_at", JsonValue::from("2026-01-05T00:00:00.000Z")),
    ]);
    let text = canonicalize(&JsonValue::Object(head)).expect("head canonicalizes");
    write_member(root, "heads/main.json", text.as_bytes());
    let current = JsonObject::from([
        ("name", JsonValue::from("main")),
        ("updated_at", JsonValue::from("2026-01-05T00:00:00.000Z")),
    ]);
    let text = canonicalize(&JsonValue::Object(current)).expect("current-head canonicalizes");
    write_member(root, "current-head.json", text.as_bytes());
    id.as_str().to_string()
}

/// A file entry carrying a POSIX mode claim, plus its content blob.
fn file_entry(root: &Path, path: &str, content: &[u8], mode: i64) -> JsonObject {
    let hash = write_blob(root, content);
    JsonObject::from([
        ("path", JsonValue::from(path)),
        ("kind", JsonValue::from("file")),
        ("hash", JsonValue::from(hash)),
        ("size", JsonValue::Int(content.len() as i64)),
        ("mode", JsonValue::Int(mode)),
    ])
}

fn link_entry(path: &str, target: &str) -> JsonObject {
    JsonObject::from([
        ("path", JsonValue::from(path)),
        ("kind", JsonValue::from("link")),
        ("target", JsonValue::from(target)),
    ])
}

/// Mint the link+mode drill store: one file with a 0o600 claim and one link
/// pointing at it. Returns (work, store, record unused).
fn links_modes_store(tag: &str) -> (PathBuf, PathBuf) {
    let work = tempdir(tag);
    let store_root = work.join("store");
    std::fs::create_dir_all(&store_root).expect("store dir");
    let entries = vec![
        file_entry(&store_root, "hello.txt", b"hello linked world\n", 0o600),
        link_entry("hello-link", "hello.txt"),
    ];
    mint_store_with_entries(&store_root, entries);
    (work, store_root)
}

#[test]
fn prove_creates_links_and_applies_modes_for_real() {
    // The rehearsal exercises the SAME effects real
    // FILES recovery will perform — links are created with verbatim targets
    // (A5) and fresh-write mode claims are chmod'd on. The verdict comes
    // from the disk, so assert the disk AND the report agree.
    let (work, store_root) = links_modes_store("links-modes");
    let store = StoreReader::new(&store_root);
    let into = work.join("into");
    let result = prove_checkpoint(&store, None, Some(&into), false, None, || 0.0).expect("prove");
    assert_eq!(
        field(&result, "state").and_then(JsonValue::as_str),
        Some(PROVED)
    );

    // The link landed with the VERBATIM target, never resolved.
    let actual = std::fs::read_link(into.join("hello-link")).expect("the link exists on disk");
    assert_eq!(actual, Path::new("hello.txt"));
    // The mode claim landed on the fresh write (POSIX-observable here).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(into.join("hello.txt"))
            .expect("meta")
            .permissions()
            .mode()
            & checkpoint_reconcile::MODE_MASK;
        assert_eq!(mode, 0o600, "the fresh write carries the claimed mode");
    }

    // The report records what ACTUALLY happened: both entries matched, the
    // link counted as a link, `written` counts file + link (each link creation
    //), and no finding survived.
    let counts = field(&result, "counts").expect("counts");
    assert_eq!(
        field(counts, "matched").and_then(JsonValue::as_int),
        Some(2)
    );
    assert_eq!(
        field(counts, "cannot-tell").and_then(JsonValue::as_int),
        Some(0)
    );
    let entries = field(&result, "entries").expect("entries");
    assert_eq!(field(entries, "links").and_then(JsonValue::as_int), Some(1));
    assert_eq!(field(entries, "files").and_then(JsonValue::as_int), Some(1));
    let summary = field(&result, "restore_summary").expect("restore_summary");
    assert_eq!(
        field(summary, "written").and_then(JsonValue::as_int),
        Some(2)
    );
    let findings = field(&result, "findings")
        .and_then(JsonValue::as_array)
        .expect("findings");
    assert!(
        findings.is_empty(),
        "a clean rehearsal lists no findings: {findings:?}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_sabotage_deleted_link_is_not_proved() {
    // The materializer's `Linked` report is the CLAIM under test: when the
    // link is gone at read-back, the disk wins and the verdict says so.
    let (work, store_root) = links_modes_store("sabotage-link-delete");
    let store = StoreReader::new(&store_root);
    let into = work.join("into");
    let result = prove_checkpoint_for_testing(
        &store,
        None,
        Some(&into),
        false,
        None,
        || 0.0,
        Some(&|scratch: &Path| {
            std::fs::remove_file(scratch.join("hello-link")).expect("sabotage unlink");
        }),
    )
    .expect("sabotage is a verdict, never a crash");
    assert_eq!(
        field(&result, "state").and_then(JsonValue::as_str),
        Some(NOT_PROVED)
    );
    let findings = field(&result, "findings")
        .and_then(JsonValue::as_array)
        .expect("findings");
    assert!(
        findings.iter().any(|finding| {
            field(finding, "path").and_then(JsonValue::as_str) == Some("hello-link")
                && field(finding, "state").and_then(JsonValue::as_str) == Some("missing")
                && field(finding, "kind").and_then(JsonValue::as_str) == Some("link")
                && field(finding, "detail").and_then(JsonValue::as_str)
                    == Some("the restore did not produce this link")
        }),
        "the proveLink ENOENT row: {findings:?}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_sabotage_retargeted_link_is_wrong_bytes() {
    // A link that points somewhere else is a restored tree that behaves
    // differently from the captured one.
    let (work, store_root) = links_modes_store("sabotage-link-retarget");
    let store = StoreReader::new(&store_root);
    let into = work.join("into");
    let result = prove_checkpoint_for_testing(
        &store,
        None,
        Some(&into),
        false,
        None,
        || 0.0,
        Some(&|scratch: &Path| {
            let link = scratch.join("hello-link");
            std::fs::remove_file(&link).expect("sabotage unlink");
            plant_symlink(Path::new("evil.txt"), &link);
        }),
    )
    .expect("sabotage is a verdict, never a crash");
    assert_eq!(
        field(&result, "state").and_then(JsonValue::as_str),
        Some(NOT_PROVED)
    );
    let findings = field(&result, "findings")
        .and_then(JsonValue::as_array)
        .expect("findings");
    assert!(
        findings.iter().any(|finding| {
            field(finding, "path").and_then(JsonValue::as_str) == Some("hello-link")
                && field(finding, "state").and_then(JsonValue::as_str) == Some("wrong-bytes")
                && field(finding, "kind").and_then(JsonValue::as_str) == Some("link")
                && field(finding, "expected").and_then(JsonValue::as_str) == Some("hello.txt")
                && field(finding, "actual").and_then(JsonValue::as_str) == Some("evil.txt")
                && field(finding, "detail").and_then(JsonValue::as_str)
                    == Some("the restored link points somewhere else")
        }),
        "the proveLink retarget row: {findings:?}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[test]
fn prove_refuses_when_a_link_effect_cannot_run() {
    // A rehearsal that could not exercise an effect the real recovery would
    // perform must SAY so rather than pass: a link whose parent path is
    // occupied by a symlink fails typed in the materializer (it never acts
    // through a symlinked parent), and prove rethrows — the same answer the
    // JS gives when the executor throws a non-cas error
    // (`restore/link-unwritable`).
    let work = tempdir("link-no-parent");
    let store_root = work.join("store");
    std::fs::create_dir_all(&store_root).expect("store dir");
    mint_store_with_entries(
        &store_root,
        vec![
            link_entry("blocker", "hello.txt"),
            link_entry("blocker/link", "hello.txt"),
        ],
    );
    let store = StoreReader::new(&store_root);
    let into = work.join("into");
    let error = prove_checkpoint(&store, None, Some(&into), false, None, || 0.0)
        .expect_err("the unexercisable effect must surface");
    let Error::Checkpoint(error) = error else {
        panic!("a typed refusal, not raw I/O");
    };
    assert!(
        !error.code.is_empty(),
        "the fs-layer refusal, carried whole: {error:?}"
    );
    let _ = std::fs::remove_dir_all(&work);
}

#[cfg(unix)]
#[test]
fn prove_readback_reads_files_modes_and_links_through_held_handle() {
    use std::os::unix::fs::PermissionsExt;

    let (work, store_root) = links_modes_store("readback-held-handle");
    let store = StoreReader::new(&store_root);
    let into = work.join("into");
    let moved_aside = work.join("moved-aside");
    let moved_for_hook = moved_aside.clone();

    // After materialization and before read-back, rename the scratch directory
    // aside and plant a decoy directory at its original path carrying wrong
    // file bytes, wrong mode (0644 vs 0600), and a wrong link target. Because
    // read-back inspects the held scratch directory handle (not `Path::join`),
    // it still observes the real materialized tree and proves it.
    let result = prove_checkpoint_for_testing(
        &store,
        None,
        Some(&into),
        false,
        None,
        || 0.0,
        Some(&move |scratch: &Path| {
            std::fs::rename(scratch, &moved_for_hook).expect("rename scratch aside");
            std::fs::create_dir(scratch).expect("plant decoy dir");
            let decoy_file = scratch.join("hello.txt");
            std::fs::write(&decoy_file, b"decoy wrong bytes").expect("plant decoy file");
            std::fs::set_permissions(&decoy_file, std::fs::Permissions::from_mode(0o644))
                .expect("decoy mode");
            plant_symlink(Path::new("decoy-target"), &scratch.join("hello-link"));
        }),
    )
    .expect("read-back through held handle succeeds");

    assert_eq!(
        field(&result, "state").and_then(JsonValue::as_str),
        Some(PROVED),
        "read-back must use the held handle, not reopen the swapped path: {result:?}"
    );
    let counts = field(&result, "counts").expect("counts");
    assert_eq!(
        field(counts, "matched").and_then(JsonValue::as_int),
        Some(2)
    );
    let findings = field(&result, "findings")
        .and_then(JsonValue::as_array)
        .expect("findings");
    assert!(findings.is_empty(), "no decoy findings: {findings:?}");

    let _ = std::fs::remove_dir_all(&moved_aside);
    let _ = std::fs::remove_dir_all(&work);
}
