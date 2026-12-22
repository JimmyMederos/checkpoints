//! Cross-reader parity: everything `checkpoint-store` publishes must be
//! readable by the EXISTING read-pure nucleus — `checkpoint-cas`'s
//! `BlobReader` (re-hashes every blob) and `checkpoint-history`'s
//! record/serial resolution. Ids are verified against independently
//! hand-written canonical forms, not against this crate's own helpers.

#![cfg_attr(windows, allow(dead_code, unused_imports, unused_variables))] // unix-only fixtures; Windows targets compile partially-unreachable helpers (review F6 baseline)
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_cas::BlobReader;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_history::records::RecordStoreReader;
use checkpoint_store::{
    init_store, init_store_with_probe, save_prefix, InitAuthorityProbe, SaveArgs,
};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "ckpt-store-readback-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        TempRoot(path)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);
const FIXED_MS: u64 = 1_787_000_000_000;

fn files_payload() -> JsonValue {
    JsonValue::Object(JsonObject::from([(
        "entries",
        JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from("a.txt")),
            ("kind", JsonValue::from("link")),
            ("target", JsonValue::from("to")),
        ]))]),
    )]))
}

/// A store published by this crate reads back through the untouched
/// read-side crates: blobs re-hash clean in the CAS reader; the record
/// verifies both hashes and resolves by its short serial.
#[test]
fn published_store_reads_back_through_history_and_cas() {
    use checkpoint_format::sha256_hex;

    let root = TempRoot::new("cross");
    let outcome = init_store(&root.0, "proj", "root", || FIXED_MS).expect("init");
    assert!(outcome.created);

    // The manifest bytes we EXPECT on disk, written out by hand (canonical:
    // codec_version < lane < payload).
    let expected_manifest = concat!(
        r#"{"codec_version":2,"lane":"files","#,
        r#""payload":{"files":[{"kind":"link","path":"a.txt","target":"to"}]}}"#
    );

    let receipt = save_prefix(
        outcome.store.publisher(),
        "proj",
        "root",
        &SaveArgs::new(
            vec![("files".into(), files_payload())],
            "2026-08-17T20:53:20.000Z",
        ),
    )
    .expect("save prefix");

    // CAS reader: re-hashes and compares before serving — a clean read is
    // itself the integrity proof.
    let manifest_hash = receipt
        .entries
        .get("files")
        .and_then(JsonValue::as_object)
        .and_then(|entry| entry.get("manifest_hash"))
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    let hash = checkpoint_format::ContentHash::new(manifest_hash.clone()).unwrap();
    let blobs = BlobReader::new(outcome.store.paths());
    let stored = blobs.read_bytes(&hash).expect("blob read");
    assert_eq!(String::from_utf8(stored).unwrap(), expected_manifest);

    // The recorded size matches the hand-written byte count.
    let entry_codec = receipt
        .entries
        .get("files")
        .and_then(JsonValue::as_object)
        .and_then(|entry| entry.get("codec_version"))
        .and_then(JsonValue::as_int)
        .unwrap();
    assert_eq!(entry_codec, 2);

    // History reader: strict decode verifies id AND integrity.
    let records = RecordStoreReader::new(root.0.join("records"));
    let ids = records.list_ids().unwrap();
    assert_eq!(ids.len(), 1);

    // Independent id check: sha256 over the hand-written canonical draft.
    let draft_canonical = format!(
        concat!(
            r#"{{"lanes":{{"files":{{"codec_version":2,"manifest_hash":"{}"}}}},"#,
            r#""parents":[],"producer":{{"app":"checkpoint","version":"0.0.0"}},"#,
            r#""project_id":"proj","root_id":"root","schema_version":"1.0","#,
            r#""timeline_id":"default","ts":"2026-08-17T20:53:20.000Z"}}"#
        ),
        manifest_hash
    );
    let expected_id = sha256_hex(draft_canonical.as_bytes());

    // Resolve by the SHORT SERIAL (8 hex chars), like any consumer would.
    let resolved = records.resolve(&expected_id[..8]).unwrap();
    assert_eq!(resolved.as_str(), expected_id);

    // And the stored record carries exactly the expected identity.
    let record = records.read(&resolved).unwrap();
    assert_eq!(record.id().as_str(), expected_id);
    let lanes = record.lanes().unwrap();
    let lane_entry = lanes.get("files").and_then(JsonValue::as_object).unwrap();
    assert_eq!(lane_entry.get("codec_version"), Some(&JsonValue::Int(2)));
    assert_eq!(
        lane_entry.get("manifest_hash").and_then(JsonValue::as_str),
        Some(manifest_hash.as_str())
    );
}

// ---------------------------------------------------------------------------
// Hardening: randomness and pinned-parent init authority (hostile).
// ---------------------------------------------------------------------------

fn salt_of(root: &std::path::Path) -> String {
    let text = String::from_utf8(std::fs::read(root.join("store.json")).unwrap()).unwrap();
    let object = checkpoint_format::parse_json(&text)
        .unwrap()
        .into_object()
        .unwrap();
    object
        .get("settings")
        .and_then(JsonValue::as_object)
        .and_then(|s| s.get("env_key_kdf"))
        .and_then(JsonValue::as_object)
        .and_then(|k| k.get("salt"))
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string()
}

/// The KDF salt is OS entropy per init: two fresh stores never share one.
/// (The removed time-xor-counter fallback made this false on Windows.)
#[test]
fn kdf_salt_differs_across_inits() {
    let a = TempRoot::new("salt-a");
    let b = TempRoot::new("salt-b");
    init_store(&a.0, "proj", "root", || FIXED_MS).unwrap();
    init_store(&b.0, "proj", "root", || FIXED_MS).unwrap();
    assert_ne!(salt_of(&a.0), salt_of(&b.0));
}

/// A store root whose final path component is a SYMLINK — dangling or
/// pointing at a real directory — refuses typed and touches nothing: an
/// attacker controlling the parent must not be able to redirect the store.
#[cfg(unix)]
#[test]
fn symlinked_store_root_refuses_and_touches_nothing() {
    use std::os::unix::fs::symlink;

    // Dangling link.
    let base = TempRoot::new("sym-dangling");
    let parent = base.0.join("p");
    std::fs::create_dir(&base.0).unwrap();
    std::fs::create_dir(&parent).unwrap();
    std::fs::write(parent.join(".sentinel"), b"keep").unwrap();
    symlink("nowhere-out-there", parent.join("store")).unwrap();
    let Err(err) = init_store(&parent.join("store"), "proj", "root", || FIXED_MS) else {
        panic!("symlinked store root must refuse");
    };
    assert_eq!(err.code, "store/root-symlink", "{err}");
    assert!(
        !parent.join("nowhere-out-there").exists(),
        "the dangling target must stay unborn"
    );
    assert_eq!(std::fs::read(parent.join(".sentinel")).unwrap(), b"keep");
    assert!(!parent.join("store.json").exists());

    // Link to a real victim directory: refused, victim untouched.
    let base = TempRoot::new("sym-victim");
    let parent = base.0.join("p");
    std::fs::create_dir(&base.0).unwrap();
    std::fs::create_dir(&parent).unwrap();
    let victim = base.0.join("victim");
    std::fs::create_dir(&victim).unwrap();
    std::fs::write(victim.join(".sentinel"), b"keep").unwrap();
    symlink(&victim, parent.join("store")).unwrap();
    let Err(err) = init_store(&parent.join("store"), "proj", "root", || FIXED_MS) else {
        panic!("symlinked store root must refuse");
    };
    assert_eq!(err.code, "store/root-symlink", "{err}");
    // The victim holds ONLY its sentinel: no layout, no config leaked in.
    assert_eq!(
        std::fs::read_dir(&victim).unwrap().count(),
        1,
        "victim directory must be untouched"
    );
    assert_eq!(std::fs::read(victim.join(".sentinel")).unwrap(), b"keep");
}

/// A non-directory at the store-root name refuses with the fs vocabulary.
#[test]
fn regular_file_at_store_root_refuses() {
    let base = TempRoot::new("file-root");
    let parent = base.0.join("p");
    std::fs::create_dir(&base.0).unwrap();
    std::fs::create_dir(&parent).unwrap();
    std::fs::write(parent.join("store"), b"i am not a directory").unwrap();
    let Err(err) = init_store(&parent.join("store"), "proj", "root", || FIXED_MS) else {
        panic!("symlinked store root must refuse");
    };
    assert_eq!(err.code, "fs/type-mismatch", "{err}");
    assert_eq!(
        std::fs::read(parent.join("store")).unwrap(),
        b"i am not a directory"
    );
}

/// Race seam (checkpoint-capture's RaceProbe convention): swaps the PARENT
/// directory after its authority is pinned, before any validation or
/// mutation. Init must refuse TYPED and write nothing through either path.
struct SwapParentRace {
    parent: PathBuf,
    moved_to: PathBuf,
}

impl SwapParentRace {
    fn new(parent: PathBuf) -> Self {
        let moved_to = parent.with_file_name(format!(
            "{}-moved",
            parent.file_name().unwrap().to_string_lossy()
        ));
        SwapParentRace { parent, moved_to }
    }
}

impl InitAuthorityProbe for SwapParentRace {
    fn on_parent_pinned(&self, _parent: &std::path::Path) {
        std::fs::rename(&self.parent, &self.moved_to).expect("swap rename");
        std::fs::create_dir(&self.parent).expect("plant decoy parent");
    }
}

#[cfg(unix)]
#[test]
fn parent_swapped_after_pin_refuses_typed_and_writes_nothing() {
    let base = TempRoot::new("swap");
    let real_parent = base.0.join("real-p");
    std::fs::create_dir(&base.0).unwrap();
    std::fs::create_dir(&real_parent).unwrap();

    let probe = SwapParentRace::new(real_parent.clone());
    let store_root = real_parent.join("store");
    let Err(err) = init_store_with_probe(&store_root, "proj", "root", || FIXED_MS, &probe) else {
        panic!("swapped parent must refuse");
    };
    assert_eq!(err.code, "store/parent-swapped", "{err}");

    // Nothing written ANYWHERE: not through the swapped name...
    assert!(
        std::fs::read_dir(&real_parent).unwrap().next().is_none(),
        "the planted decoy parent must stay empty"
    );
    // ...nor through the original inode under its new name.
    assert!(
        std::fs::read_dir(&probe.moved_to).unwrap().next().is_none(),
        "the renamed-away parent must stay empty"
    );
}

/// Pin: nested nonexistent parents still bootstrap (recursive ensure)
/// — the hardening boundary is the FINAL component,
/// not ancestor creation.
#[test]
fn nested_missing_parents_still_bootstrap_the_store() {
    let base = TempRoot::new("nested");
    let deep = base.0.join("a/b/c/store");
    let outcome = init_store(&deep, "proj", "root", || FIXED_MS).expect("init");
    assert!(outcome.created);
    for dir in ["objects", "records", "heads", "tmp"] {
        assert!(deep.join(dir).is_dir(), "{dir} must exist");
    }
}
