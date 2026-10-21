//! Tests for `BlobReader` — deterministic, tempdir-based, never touching a
//! real `.checkpoints` store. The one exception is the fixture test, which
//! COPIES a real JS-written blob out of `checkpoint-conformance/fixtures/`
//! into its own temp dir before reading (the fixture is never read in place
//! by a test that could write).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use checkpoint_cas::{BlobReader, MAX_READ_BYTES};
use checkpoint_format::error::ErrorKind;
use checkpoint_format::{layout, sha256_hex, ContentHash, JsonObject, JsonValue, StorePaths};

// ------------------------------------------------------------------ helpers

/// A unique temp dir, removed on drop.
struct TempStore {
    root: PathBuf,
    paths: StorePaths,
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

impl TempStore {
    fn new(label: &str) -> TempStore {
        let unique = format!(
            "checkpoint-cas-test-{label}-{}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let paths = layout(&root);
        fs::create_dir_all(&paths.objects_dir).unwrap();
        TempStore { root, paths }
    }

    fn reader(&self) -> BlobReader {
        BlobReader::new(&self.paths)
    }

    /// Write `bytes` as the object for `hash`, exactly where the layout puts
    /// it. Returns the validated hash.
    fn place(&self, bytes: &[u8]) -> ContentHash {
        let hash = ContentHash::new(sha256_hex(bytes)).unwrap();
        self.place_as(&hash, bytes);
        hash
    }

    /// Write `bytes` under `hash`'s address WITHOUT hashing them (for the
    /// corrupt case).
    fn place_as(&self, hash: &ContentHash, bytes: &[u8]) -> PathBuf {
        let target = self
            .paths
            .objects_dir
            .join(hash.shard())
            .join(hash.as_str());
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, bytes).unwrap();
        target
    }
}

impl Drop for TempStore {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn whole_descriptor(hash: &ContentHash) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("kind", JsonValue::from("whole")),
        ("hash", JsonValue::from(hash.as_str())),
    ]))
}

fn hash_of(bytes: &[u8]) -> ContentHash {
    ContentHash::new(sha256_hex(bytes)).unwrap()
}

/// A 64-hex hash with no object behind it.
fn absent_hash() -> ContentHash {
    hash_of(b"definitely not in this store")
}

/// Effective uid from /proc (Linux); None when undeterminable.
// Windows-target builds compile this file but never link the Linux-only
// helpers it defines beside their only callers — dead-code is expected
// there, not a defect (cross-target warnings discipline, review F6).
#[cfg_attr(windows, allow(dead_code))]
fn effective_uid() -> Option<u32> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("Uid:"))?;
    // "Uid:\treal\teffective\tsaved\tfs"
    line.split_whitespace().nth(2)?.parse().ok()
}

// ------------------------------------------------------------------ tests

#[test]
fn round_trip_through_all_four_entry_points() {
    let store = TempStore::new("round-trip");
    let bytes = b"hello checkpoint cas \xf0\x9f\x93\xa6";
    let hash = store.place(bytes);
    let reader = store.reader();

    assert_eq!(reader.has(&hash), Ok(true));
    assert_eq!(reader.size(&hash), Ok(bytes.len() as u64));
    assert_eq!(reader.read_bytes(&hash).unwrap(), bytes);
    assert_eq!(reader.read_all(&whole_descriptor(&hash)).unwrap(), bytes);

    // A descriptor may carry extra fields; only `kind` is gated.
    let descriptor = JsonValue::Object(JsonObject::from([
        ("kind", JsonValue::from("whole")),
        ("hash", JsonValue::from(hash.as_str())),
        ("extra", JsonValue::Int(1)),
    ]));
    assert_eq!(reader.read_all(&descriptor).unwrap(), bytes);
}

#[test]
fn empty_blob_round_trips() {
    let store = TempStore::new("empty");
    let hash = store.place(b"");
    let reader = store.reader();
    assert_eq!(reader.size(&hash), Ok(0));
    assert_eq!(reader.read_bytes(&hash).unwrap(), Vec::<u8>::new());
}

#[test]
fn corrupt_object_is_reported_and_left_in_place() {
    let store = TempStore::new("corrupt");
    let hash = hash_of(b"original bytes");
    let tampered = b"tampered bytes";
    let path = store.place_as(&hash, tampered);
    let reader = store.reader();

    let error = reader.read_bytes(&hash).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Integrity);
    assert_eq!(error.code, "cas/corrupt-object");
    assert_eq!(
        error.message,
        format!(
            "object {hash} failed verification (bytes hash to {}); not quarantined (this was a read-only check)",
            sha256_hex(tampered)
        )
    );
    assert_eq!(
        error.detail.get("hash"),
        Some(&JsonValue::from(hash.as_str()))
    );
    assert_eq!(
        error.detail.get("actual"),
        Some(&JsonValue::from(sha256_hex(tampered)))
    );
    assert_eq!(error.detail.get("quarantined"), Some(&JsonValue::Null));

    // Read-only divergence from the JS: the bytes are NOT quarantined — the
    // object is still there, no quarantine dir was created, and a second
    // read reports cas/corrupt-object again (JS: cas/missing-object).
    assert!(path.exists());
    assert!(!store.paths.quarantine_dir.exists());
    let second = reader.read_bytes(&hash).unwrap_err();
    assert_eq!(second.code, "cas/corrupt-object");

    // Presence and size are still honest facts about the corrupt object.
    assert_eq!(reader.has(&hash), Ok(true));
    assert_eq!(reader.size(&hash), Ok(tampered.len() as u64));
}

#[test]
fn missing_object_is_a_separate_fact() {
    let store = TempStore::new("missing");
    let hash = absent_hash();
    let reader = store.reader();

    assert_eq!(reader.has(&hash), Ok(false));

    for error in [
        reader.size(&hash).unwrap_err(),
        reader.read_bytes(&hash).unwrap_err(),
        reader.read_all(&whole_descriptor(&hash)).unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Refusal);
        assert_eq!(error.code, "cas/missing-object");
        assert_eq!(error.message, format!("object {hash} is not in this store"));
        assert_eq!(
            error.detail,
            JsonObject::from([("hash", JsonValue::from(hash.as_str()))])
        );
    }
}

#[test]
fn descriptors_of_any_other_shape_are_refused_by_name() {
    let store = TempStore::new("descriptor");
    let hash = store.place(b"content");
    let reader = store.reader();

    // The JS matrix (test/checkpoint-engine.test.mjs "content reads back
    // whole, and a descriptor of any other shape is refused"): chunked,
    // undefined kind, null — plus every other non-"whole" shape.
    let bad = [
        JsonValue::Object(JsonObject::from([
            ("kind", JsonValue::from("chunked")),
            ("hash", JsonValue::from(hash.as_str())),
            ("chunks", JsonValue::Array(vec![])),
        ])),
        JsonValue::Object(JsonObject::from([("hash", JsonValue::from(hash.as_str()))])),
        JsonValue::Null,
        JsonValue::from("whole"),
        JsonValue::Int(0),
        JsonValue::Array(vec![]),
        JsonValue::Object(JsonObject::from([("kind", JsonValue::Null)])),
    ];
    for descriptor in &bad {
        let error = reader.read_all(descriptor).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Refusal);
        assert_eq!(error.code, "cas/bad-descriptor", "{descriptor:?}");
        assert_eq!(error.message, "content descriptor must be whole");
        assert_eq!(
            error.detail,
            JsonObject::from([("descriptor", descriptor.clone())])
        );
    }

    // A non-64-hex string hash goes through the JS regex gate verbatim.
    let error = reader
        .read_all(&JsonValue::Object(JsonObject::from([
            ("kind", JsonValue::from("whole")),
            ("hash", JsonValue::from("xyz")),
        ])))
        .unwrap_err();
    assert_eq!(error.code, "cas/bad-hash");
    assert_eq!(error.message, "not a sha256 hex address: xyz");
    assert_eq!(
        error.detail,
        JsonObject::from([("hash", JsonValue::from("xyz"))])
    );

    // Non-string hashes reproduce the JS String() coercion in the message.
    for (value, rendered) in [
        (JsonValue::Null, "null"),
        (JsonValue::Bool(true), "true"),
        (JsonValue::Int(42), "42"),
        (JsonValue::Int(9_007_199_254_740_993), "9007199254740993"),
        (
            JsonValue::Array(vec![JsonValue::Int(1), JsonValue::Null, JsonValue::Int(2)]),
            "1,,2",
        ),
        (JsonValue::Object(JsonObject::new()), "[object Object]"),
    ] {
        let error = reader
            .read_all(&JsonValue::Object(JsonObject::from([
                ("kind", JsonValue::from("whole")),
                ("hash", value.clone()),
            ])))
            .unwrap_err();
        assert_eq!(error.code, "cas/bad-hash", "{value:?}");
        assert_eq!(
            error.message,
            format!("not a sha256 hex address: {rendered}")
        );
        assert_eq!(error.detail, JsonObject::from([("hash", value)]));
    }

    // A missing hash key is `undefined` in JS: the message matches the JS
    // coercion, the detail carries null (JsonValue has no undefined).
    let error = reader
        .read_all(&JsonValue::Object(JsonObject::from([(
            "kind",
            JsonValue::from("whole"),
        )])))
        .unwrap_err();
    assert_eq!(error.code, "cas/bad-hash");
    assert_eq!(error.message, "not a sha256 hex address: undefined");
    assert_eq!(error.detail, JsonObject::from([("hash", JsonValue::Null)]));
}

#[cfg(unix)]
#[test]
fn symlinked_object_file_is_unreadable_never_read_through() {
    use std::os::unix::fs::symlink;

    let store = TempStore::new("symlink");
    let reader = store.reader();
    let bytes = b"symlink target bytes";
    let hash = hash_of(bytes);

    // A symlink at the object path pointing at bytes that DO hash correctly:
    // the JS would serve them (stat/open follow symlinks); we fail closed.
    let outside = store.root.join("outside.bin");
    fs::write(&outside, bytes).unwrap();
    let object_path = store
        .paths
        .objects_dir
        .join(hash.shard())
        .join(hash.as_str());
    fs::create_dir_all(object_path.parent().unwrap()).unwrap();
    symlink(&outside, &object_path).unwrap();

    for error in [
        reader.has(&hash).unwrap_err(),
        reader.size(&hash).unwrap_err(),
        reader.read_bytes(&hash).unwrap_err(),
        reader.read_all(&whole_descriptor(&hash)).unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Refusal);
        assert_eq!(error.code, "cas/object-unreadable");
        // Fail-closed, no underlying errno: "UNKNOWN" — itself in the
        // pinned cannot-tell vocabulary.
        assert_eq!(error.detail.get("code"), Some(&JsonValue::from("UNKNOWN")));
        assert_eq!(
            error.detail.get("io_kind"),
            Some(&JsonValue::from("Symlink"))
        );
        assert_eq!(
            error.detail.get("hash"),
            Some(&JsonValue::from(hash.as_str()))
        );
    }

    // Above all: it must never read as absent.
    assert_ne!(reader.has(&hash), Ok(false));
}

#[test]
fn oversized_object_is_refused_not_read() {
    let store = TempStore::new("oversized");
    let hash = absent_hash();
    let reader = store.reader();

    // Sparse file: length past the cap, no real blocks behind it.
    let object_path = store
        .paths
        .objects_dir
        .join(hash.shard())
        .join(hash.as_str());
    fs::create_dir_all(object_path.parent().unwrap()).unwrap();
    let file = fs::File::create(&object_path).unwrap();
    file.set_len(MAX_READ_BYTES + 1).unwrap();
    drop(file);

    // The read refuses by size before reading a byte.
    let error = reader.read_bytes(&hash).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Refusal);
    assert_eq!(error.code, "cas/object-too-large");
    assert_eq!(
        error.detail.get("size"),
        Some(&JsonValue::Int((MAX_READ_BYTES + 1) as i64))
    );
    assert_eq!(
        error.detail.get("limit"),
        Some(&JsonValue::Int(MAX_READ_BYTES as i64))
    );

    // Presence and size remain honest facts (the cap bounds READS only).
    assert_eq!(reader.has(&hash), Ok(true));
    assert_eq!(reader.size(&hash), Ok(MAX_READ_BYTES + 1));
}

#[cfg(unix)]
#[test]
fn unreadable_object_is_cannot_tell_never_absent() {
    use std::os::unix::fs::PermissionsExt;

    if effective_uid() == Some(0) {
        eprintln!(
            "SKIP unreadable_object_is_cannot_tell_never_absent: running as root, chmod 000 does not deny root"
        );
        return;
    }

    let store = TempStore::new("unreadable");
    let hash = store.place(b"unreadable content");
    let reader = store.reader();
    let shard_dir = store.paths.objects_dir.join(hash.shard());

    // Deny access at the shard directory so even stat fails (a chmod 000
    // FILE still stats fine; the JS propagates EACCES either way).
    fs::set_permissions(&shard_dir, fs::Permissions::from_mode(0o000)).unwrap();

    for error in [
        reader.has(&hash).unwrap_err(),
        reader.size(&hash).unwrap_err(),
        reader.read_bytes(&hash).unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Refusal);
        assert_eq!(error.code, "cas/object-unreadable");
        // The Node errno spelling, byte-exact: the JS propagates a raw OS
        // error whose `.code` is "EACCES", and cannot-tell surfaces read
        // exactly this from detail.code.
        assert_eq!(error.detail.get("code"), Some(&JsonValue::from("EACCES")));
        assert_eq!(
            error.detail.get("io_kind"),
            Some(&JsonValue::from("PermissionDenied"))
        );
        assert!(error.detail.contains_key("cause"));
    }

    fs::set_permissions(&shard_dir, fs::Permissions::from_mode(0o755)).unwrap();
    // Back to readable: presence and content again.
    assert_eq!(reader.has(&hash), Ok(true));
    assert_eq!(reader.read_bytes(&hash).unwrap(), b"unreadable content");
}

#[test]
fn io_error_kind_discriminates_unreadable_causes() {
    // NotFound maps to the missing/unreadable split everywhere else; here a
    // dangling shard path component yields the ENOENT answer, not an error.
    let store = TempStore::new("enoent");
    let hash = absent_hash();
    assert_eq!(store.reader().has(&hash), Ok(false));
    let _ = io::Error::from(io::ErrorKind::NotFound); // keep io import honest

    // A second errno spelling through the public surface: a regular file
    // where the shard DIRECTORY belongs makes every lookup fail ENOTDIR —
    // unreadable (cannot-tell), never absent, never missing.
    let store = TempStore::new("enotdir");
    let hash = absent_hash();
    fs::write(
        store.paths.objects_dir.join(hash.shard()),
        b"not a directory",
    )
    .unwrap();
    let reader = store.reader();
    for error in [
        reader.has(&hash).unwrap_err(),
        reader.size(&hash).unwrap_err(),
    ] {
        assert_eq!(error.kind, ErrorKind::Refusal);
        assert_eq!(error.code, "cas/object-unreadable");
        assert_eq!(error.detail.get("code"), Some(&JsonValue::from("ENOTDIR")));
        assert_eq!(
            error.detail.get("io_kind"),
            Some(&JsonValue::from("NotADirectory"))
        );
    }
}

#[test]
fn real_js_written_blob_verifies() {
    // Lane C fixture, READ-ONLY source, copied into our temp dir first.
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../checkpoint-conformance/fixtures/full-lanes/objects/dd/ddfbf4d52923d9deeab8b358263f2260e9f84b843a28709d318cb68764690886");
    assert!(
        fixture.is_file(),
        "checkpoint-conformance fixtures not present at {fixture:?} — a vacuous green is false evidence (F-10)"
    );
    let bytes = fs::read(&fixture).unwrap();
    let hash = ContentHash::new(fixture.file_name().unwrap().to_str().unwrap()).unwrap();
    // Sanity: the fixture name really is the sha256 of its bytes.
    assert_eq!(hash.as_str(), sha256_hex(&bytes));

    let store = TempStore::new("js-fixture");
    store.place_as(&hash, &bytes);
    let reader = store.reader();

    assert_eq!(reader.has(&hash), Ok(true));
    assert_eq!(reader.size(&hash), Ok(bytes.len() as u64));
    assert_eq!(reader.read_bytes(&hash).unwrap(), bytes);
    assert_eq!(reader.read_all(&whole_descriptor(&hash)).unwrap(), bytes);
}
