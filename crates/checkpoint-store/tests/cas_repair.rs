//! Corrupt-object REPAIR laws (publish.rs module doc §"Corrupt-object
//! repair"): a damaged object at an address no longer blocks saving the same
//! content — the damaged bytes are filed under `quarantine/`, the verified
//! bytes are republished through the normal crash-safe path, and the receipt
//! says so. Nothing is ever deleted; every failure leaves the address either
//! holding the damaged bytes (refusal) or empty (a kill between the two
//! steps), never half-written.
//!
//! The kill test respawns this test binary as the publishing child
//! (`cas_repair_child`, dispatched by env), pauses it at
//! `cas:quarantined-before-republish`, and SIGKILLs it there.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use checkpoint_format::{sha256_hex, CheckpointError, JsonValue};
use checkpoint_history::store::StoreReader;
use checkpoint_integrity::verify::{verify_store, VERIFY_DAMAGED, VERIFY_INTACT};
use checkpoint_store::{init_store, EntropySource, Publisher};
use checkpoint_testdir::TestDir;

const FIXED_MS: u64 = 1_787_000_000_000;
const ENV_CHILD_ROOT: &str = "CKPT_RS_CAS_REPAIR_ROOT";
const ENV_CHILD_BYTES: &str = "CKPT_RS_CAS_REPAIR_BYTES";

fn temp_dir(label: &str) -> TestDir {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "ckpt-store-casrepair-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    TestDir::adopt(path)
}

/// A store at `<scratch>/store`; the whole scratch directory goes when this
/// drops.
struct Store {
    root: PathBuf,
    _scratch: TestDir,
}

impl Store {
    fn in_scratch(scratch: TestDir) -> Store {
        Store {
            root: scratch.join("store"),
            _scratch: scratch,
        }
    }
}

impl std::ops::Deref for Store {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.root
    }
}

impl AsRef<Path> for Store {
    fn as_ref(&self) -> &Path {
        &self.root
    }
}

/// A child process killed and reaped when this drops, so a failing test
/// never leaves it running (or holding its scratch directory).
struct Reaped(std::process::Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn fresh_store(label: &str) -> Store {
    let root = Store::in_scratch(temp_dir(label));
    init_store(&root, "proj", "root", || FIXED_MS).unwrap();
    root
}

fn address(root: &Path, bytes: &[u8]) -> PathBuf {
    let hash = sha256_hex(bytes);
    root.join("objects").join(&hash[..2]).join(&hash)
}

fn quarantine_names(root: &Path) -> Vec<String> {
    match std::fs::read_dir(root.join("quarantine")) {
        Ok(entries) => {
            let mut names: Vec<String> = entries
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
        Err(_) => Vec::new(),
    }
}

/// The publishing child of the kill test: dispatched by env, a no-op in an
/// ordinary `cargo test` run.
#[test]
fn cas_repair_child() {
    let (Ok(root), Ok(bytes)) = (
        std::env::var(ENV_CHILD_ROOT),
        std::env::var(ENV_CHILD_BYTES),
    ) else {
        return;
    };
    let bytes = std::fs::read(bytes).unwrap();
    let publisher = Publisher::open(Path::new(&root)).unwrap();
    publisher.publish_bytes("blob", &bytes).unwrap();
}

/// Same-length wrong bytes: quarantined under the pinned name, republished,
/// reported on the receipt; the next publish is a plain dedup.
#[test]
fn corrupt_object_is_quarantined_and_republished() {
    let root = fresh_store("same-len");
    let publisher = Publisher::open(&root).unwrap();
    let bytes = b"equal-length-A";
    let first = publisher.publish_bytes("blob", bytes).unwrap();
    assert!(!first.deduped && first.repaired.is_none());

    let damaged = b"equal-length-B";
    assert_eq!(bytes.len(), damaged.len());
    std::fs::write(address(&root, bytes), damaged).unwrap();

    let repaired = publisher.publish_bytes("blob", bytes).unwrap();
    assert!(!repaired.deduped, "a repair is a publish, not a dedup");
    assert_eq!(repaired.hash, first.hash);
    let expected = format!(
        "quarantine/{}.{}.bin",
        first.hash.as_str(),
        &sha256_hex(damaged)[..8]
    );
    assert_eq!(
        repaired.repaired.as_ref().map(|r| r.quarantined.clone()),
        Some(Some(expected.clone())),
        "receipt names the quarantine file"
    );
    // Address holds the verified bytes; the damaged bytes are filed intact.
    assert_eq!(std::fs::read(address(&root, bytes)).unwrap(), bytes);
    assert_eq!(std::fs::read(root.join(&expected)).unwrap(), damaged);

    // Ordinary follow-up: plain dedup, no repair report.
    let again = publisher.publish_bytes("blob", bytes).unwrap();
    assert!(again.deduped);
    assert!(again.repaired.is_none());
    assert_eq!(quarantine_names(&root).len(), 1);
    // No staging litter.
    assert_eq!(std::fs::read_dir(root.join("tmp")).unwrap().count(), 0);
}

/// Wrong LENGTH takes the same road (the size gate is a corruption verdict
/// too), and a SECOND identical damage gets a disambiguated name instead of
/// overwriting the first piece of evidence.
#[test]
fn wrong_length_object_is_repaired_and_repeat_damage_never_overwrites_evidence() {
    let root = fresh_store("wrong-len");
    let publisher = Publisher::open(&root).unwrap();
    let bytes = b"size-gate-payload";
    publisher.publish_bytes("blob", bytes).unwrap();
    let damaged = b"size-gate-payload-trailing";

    let mut filed = Vec::new();
    for _ in 0..2 {
        std::fs::write(address(&root, bytes), damaged).unwrap();
        let receipt = publisher.publish_bytes("blob", bytes).unwrap();
        let quarantined = receipt
            .repaired
            .expect("repaired")
            .quarantined
            .expect("filed");
        assert_eq!(std::fs::read(root.join(&quarantined)).unwrap(), damaged);
        filed.push(quarantined);
    }
    assert_ne!(
        filed[0], filed[1],
        "second damage must not clobber the first"
    );
    assert_eq!(quarantine_names(&root).len(), 2);
    assert_eq!(std::fs::read(address(&root, bytes)).unwrap(), bytes);
}

/// Only plain wrong-content REGULAR FILES are repairable: a directory at the
/// address still refuses and is left alone.
#[test]
fn non_file_occupant_still_refuses() {
    let root = fresh_store("dir-occupant");
    let publisher = Publisher::open(&root).unwrap();
    let bytes = b"occupied-by-a-directory";
    let hash = sha256_hex(bytes);
    std::fs::create_dir_all(root.join("objects").join(&hash[..2]).join(&hash)).unwrap();

    let err = publisher.publish_bytes("blob", bytes).unwrap_err();
    assert_eq!(err.code, "cas/corrupt-object", "{err}");
    assert!(address(&root, bytes).is_dir());
    assert!(quarantine_names(&root).is_empty());
}

/// FAIL CLOSED: when the damaged bytes cannot be filed (here `quarantine`
/// is a regular file), the publish refuses and the damaged bytes stay where
/// they were — never overwritten without a copy.
#[test]
fn unfileable_quarantine_refuses_and_leaves_the_damaged_bytes() {
    let root = fresh_store("no-quarantine");
    let publisher = Publisher::open(&root).unwrap();
    let bytes = b"cannot-quarantine-me";
    publisher.publish_bytes("blob", bytes).unwrap();
    std::fs::write(address(&root, bytes), b"damaged-damaged-damaged").unwrap();
    std::fs::write(root.join("quarantine"), b"i am in the way").unwrap();

    let err = publisher.publish_bytes("blob", bytes).unwrap_err();
    assert!(
        err.code.starts_with("fs/") || err.code.starts_with("cas/"),
        "typed refusal, got {err}"
    );
    assert_eq!(
        std::fs::read(address(&root, bytes)).unwrap(),
        b"damaged-damaged-damaged"
    );
}

struct DeadEntropy;

impl EntropySource for DeadEntropy {
    fn fill(&self, _buf: &mut [u8]) -> Result<(), CheckpointError> {
        Err(checkpoint_format::error::refusal(
            "random/entropy-unavailable",
            "test source",
            checkpoint_format::JsonObject::new(),
        ))
    }
}

/// A republish that fails AFTER the quarantine rolls the damaged bytes back
/// to the address: the failed call leaves the store as it found it (the
/// address is never emptied by a refusal) and the original error stands.
#[test]
fn failed_republish_puts_the_damaged_bytes_back() {
    let root = fresh_store("rollback");
    let bytes = b"republish-will-fail";
    Publisher::open(&root)
        .unwrap()
        .publish_bytes("blob", bytes)
        .unwrap();
    std::fs::write(address(&root, bytes), b"damaged-bytes-here-").unwrap();

    // Staging-name entropy fails => the republish cannot even stage.
    let failing = Publisher::open_with_entropy(&root, Arc::new(DeadEntropy)).unwrap();
    let err = failing.publish_bytes("blob", bytes).unwrap_err();
    assert_eq!(err.code, "random/entropy-unavailable", "{err}");
    assert_eq!(
        std::fs::read(address(&root, bytes)).unwrap(),
        b"damaged-bytes-here-",
        "address restored to the (still corrupt) pre-call state"
    );
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), &dest).unwrap();
        }
    }
}

/// A verified-intact conformance store with one object damaged in place.
/// Returns (store root, object path, ORIGINAL bytes).
fn damaged_fixture(tag: &str) -> (Store, PathBuf, Vec<u8>) {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("checkpoint-conformance")
        .join("fixtures")
        .join("single-files");
    let store = Store::in_scratch(temp_dir(tag));
    copy_dir(&fixtures, &store);
    let reader = StoreReader::new(&store);
    let verdict = verify_store(&reader, None, true, || 0.0).unwrap();
    assert_eq!(state_of(&verdict), VERIFY_INTACT, "fixture baseline");

    let objects = store.join("objects");
    let mut found = None;
    for shard in std::fs::read_dir(&objects).unwrap() {
        let shard = shard.unwrap().path();
        for entry in std::fs::read_dir(&shard).unwrap() {
            found = Some(entry.unwrap().path());
        }
    }
    let path = found.expect("an object");
    let original = std::fs::read(&path).unwrap();
    let mut damaged = original.clone();
    let last = damaged.len() - 1;
    damaged[last] ^= 0xff;
    std::fs::write(&path, &damaged).unwrap();
    (store, path, original)
}

fn state_of(verdict: &JsonValue) -> &str {
    verdict
        .as_object()
        .and_then(|o| o.get("state"))
        .and_then(JsonValue::as_str)
        .expect("state")
}

/// End to end: a damaged store verifies DAMAGED; saving the same content
/// repairs it; verify is INTACT again and the evidence is on disk.
#[test]
fn repaired_store_verifies_intact_and_keeps_the_evidence() {
    let (store, path, original) = damaged_fixture("verify-intact");
    let reader = StoreReader::new(&store);
    let before = verify_store(&reader, None, true, || 0.0).unwrap();
    assert_eq!(state_of(&before), VERIFY_DAMAGED);

    let damaged = std::fs::read(&path).unwrap();
    let publisher = Publisher::open(&store).unwrap();
    let receipt = publisher.publish_bytes("blob", &original).unwrap();
    let quarantined = receipt.repaired.unwrap().quarantined.unwrap();
    assert_eq!(std::fs::read(store.join(&quarantined)).unwrap(), damaged);

    let after = verify_store(&reader, None, true, || 0.0).unwrap();
    assert_eq!(state_of(&after), VERIFY_INTACT);
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

/// KILL BETWEEN quarantine and republish: the address is EMPTY (verify says
/// damaged/missing with the quarantine named — never intact) and the next
/// save simply republishes, after which verify is INTACT.
#[test]
fn kill_between_quarantine_and_republish_is_recoverable() {
    let (store, path, original) = damaged_fixture("kill");
    let damaged = std::fs::read(&path).unwrap();
    let scratch = store.parent().unwrap().to_path_buf();
    let bytes_file = scratch.join("original.bin");
    std::fs::write(&bytes_file, &original).unwrap();
    let signal = scratch.join("pause.signal");
    let release = scratch.join("pause.release");

    let mut child = Reaped(
        Command::new(std::env::current_exe().unwrap())
            .args(["cas_repair_child", "--exact", "--nocapture"])
            .env(ENV_CHILD_ROOT, store.as_os_str())
            .env(ENV_CHILD_BYTES, &bytes_file)
            .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
            .env("CHECKPOINT_PAUSE_AT", "cas:quarantined-before-republish")
            .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
            .env("CHECKPOINT_PAUSE_RELEASE", &release)
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while !signal.exists() {
        assert!(Instant::now() < deadline, "child never reached the pause");
        std::thread::sleep(Duration::from_millis(10));
    }
    child.0.kill().unwrap();
    assert!(!child.0.wait().unwrap().success());

    // The window's state: address empty, damaged bytes safely filed.
    assert!(!path.exists(), "address is empty, not half-written");
    let names = quarantine_names(&store);
    assert_eq!(names.len(), 1);
    assert_eq!(
        std::fs::read(store.join("quarantine").join(&names[0])).unwrap(),
        damaged
    );
    let reader = StoreReader::new(&store);
    let mid = verify_store(&reader, None, true, || 0.0).unwrap();
    assert_ne!(state_of(&mid), VERIFY_INTACT, "never intact while missing");
    assert_eq!(state_of(&mid), VERIFY_DAMAGED);

    // Recovery is just the next save.
    let publisher = Publisher::open(&store).unwrap();
    let receipt = publisher.publish_bytes("blob", &original).unwrap();
    assert!(!receipt.deduped);
    assert!(receipt.repaired.is_none(), "address was empty: plain write");
    let after = verify_store(&reader, None, true, || 0.0).unwrap();
    assert_eq!(state_of(&after), VERIFY_INTACT);
    assert_eq!(quarantine_names(&store), names, "evidence retained");
}
