//! Promote hardening, second adversarial round (Gate 2 wave-1):
//!
//! BLOCKER 1 — the post-promote verification must prove the file at the
//! promoted name IS the staged inode (identity leg) and, when the caller
//! supplies a `ContentExpectation`, holds the staged BYTES (content leg,
//! stream-hashed through the no-follow opened handle under the caller's
//! role budget). A swap of any kind between rename and verification earns
//! a typed refusal (`fs/promote-unverified` with machine-readable
//! `reason`), never a success receipt.
//!
//! BLOCKER 2 — the root NAME binding is revalidated once more after dest
//! sync and immediately before the receipt: bytes may be published AND
//! durable, yet a root swapped mid-flight refuses the RECEIPT
//! (`fs/root-identity-changed`) because the truth is unreachable through
//! the operator's store path.
//!
//! All races are injected deterministically through the test-only
//! observers (`on_boundary` / none needed here beyond boundaries); there
//! are no sleeps anywhere.

#![cfg(target_os = "linux")]

mod support;

use checkpoint_fs::{ByteBudget, ContentExpectation, PublishOptions, StdRootedDir};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use support::TempDir;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(bytes);
    hasher.finalize()[..]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The store-root name-swap adversary: rename the root away (keeping its
/// inode, detached) and plant a fresh directory at its name. Returns the
/// moved tree's path so tests can assert where the bytes actually landed.
fn swap_root_name(base: &Path) -> PathBuf {
    let root = base.join("store");
    let moved = base.join(format!(
        "store-swapped-away-{}",
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::rename(&root, &moved).expect("rename store root away");
    std::fs::create_dir(&root).expect("plant replacement root");
    moved
}

fn reason_of(err: &checkpoint_format::CheckpointError) -> String {
    match err.detail.get("reason") {
        Some(checkpoint_format::JsonValue::Str(s)) => s.clone(),
        other => panic!("no machine-readable reason in {err}: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Test 1: final-name swapped for a DIFFERENT REGULAR FILE at save:promoted.
// ---------------------------------------------------------------------------

#[test]
fn final_name_swapped_for_a_regular_file_refuses_identity() {
    let base = TempDir::new("swap-regular");
    let root_path = base.path().join("store");
    std::fs::create_dir(&root_path).unwrap();
    let root = StdRootedDir::open(&root_path).unwrap();

    let staged = root
        .stage_publication("tmp", "blob", b"staged bytes", PublishOptions::DURABLE)
        .unwrap();

    let final_path = root_path.join("objects/2c/deadbeef");
    let swap = std::sync::Mutex::new(Some(final_path.clone()));
    let on_boundary = move |name: &str| {
        if name == "save:promoted" {
            // Adversary: replace the just-renamed file with attacker bytes.
            let path = swap.lock().unwrap().take().expect("fired twice");
            std::fs::remove_file(&path).unwrap();
            // Churn the pathname repeatedly to make immediate identity reuse
            // attractive. The retained staging handle must keep the promoted
            // inode alive and therefore ineligible for reuse throughout.
            for round in 0..128 {
                std::fs::write(&path, format!("attacker-{round}")).unwrap();
                std::fs::remove_file(&path).unwrap();
            }
            std::fs::write(&path, b"attacker bytes").unwrap();
        }
    };
    let options = PublishOptions {
        fsync: true,
        on_boundary: Some(&on_boundary),
        on_pre_promote: None,
        expected_content: None,
    };

    let err = staged
        .promote("objects/2c", "deadbeef", options)
        .unwrap_err();
    assert_eq!(err.code, "fs/promote-unverified", "{err}");
    assert_eq!(reason_of(&err), "identity");

    // The attacker's content is present but NOT certified: no receipt was
    // issued for it.
    assert_eq!(std::fs::read(&final_path).unwrap(), b"attacker bytes");

    // Staging accounted: the consumed staging name left nothing in tmp/
    // (the Drop sweep is a harmless ENOENT).
    let leftovers: Vec<_> = std::fs::read_dir(root_path.join("tmp")).unwrap().collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

// ---------------------------------------------------------------------------
// Test 2: final-name replaced by a SYMLINK; the target is never followed.
// ---------------------------------------------------------------------------

#[test]
fn final_name_replaced_by_a_symlink_refuses_and_never_follows_it() {
    let base = TempDir::new("swap-symlink");
    let root_path = base.path().join("store");
    std::fs::create_dir(&root_path).unwrap();
    let root = StdRootedDir::open(&root_path).unwrap();

    // Outside sentinel: readable, known content. If ANY code path followed
    // or opened the link, this content would still be unchanged (read-only),
    // so the PROOF of never-followed is the error CLASS below: the verifier's
    // no-follow open fails ELOOP-shaped (typed fs/promote-unverified,
    // reason "identity"), whereas a following open of this existing target
    // would have succeeded and produced a receipt instead.
    let sentinel = TempDir::new("swap-symlink-sentinel");
    let sentinel_file = sentinel.path().join("sentinel");
    std::fs::write(&sentinel_file, b"sentinel-bytes").unwrap();

    let staged = root
        .stage_publication("tmp", "blob", b"in flight", PublishOptions::DURABLE)
        .unwrap();

    let final_path = root_path.join("objects/2c/deadbeef");
    let link_target = sentinel_file.clone();
    let swap = std::sync::Mutex::new(Some((final_path.clone(), link_target)));
    let on_boundary = move |name: &str| {
        if name == "save:promoted" {
            let (path, target) = swap.lock().unwrap().take().expect("fired twice");
            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(&target, &path).unwrap();
        }
    };
    let options = PublishOptions {
        fsync: true,
        on_boundary: Some(&on_boundary),
        on_pre_promote: None,
        expected_content: None,
    };

    let err = staged
        .promote("objects/2c", "deadbeef", options)
        .unwrap_err();
    assert_eq!(err.code, "fs/promote-unverified", "{err}");
    assert_eq!(reason_of(&err), "identity");

    // Sentinel untouched; the name is still a link (nothing wrote through).
    assert_eq!(std::fs::read(&sentinel_file).unwrap(), b"sentinel-bytes");
    assert!(final_path
        .symlink_metadata()
        .unwrap()
        .file_type()
        .is_symlink());
}

// ---------------------------------------------------------------------------
// Test 3: same-inode CONTENT mutation — identity passes, content leg fires.
// ---------------------------------------------------------------------------

#[test]
fn same_inode_content_mutation_refuses_content_leg() {
    let base = TempDir::new("mutate-content");
    let root_path = base.path().join("store");
    std::fs::create_dir(&root_path).unwrap();
    let root = StdRootedDir::open(&root_path).unwrap();

    let original = b"original-bytes";
    let staged = root
        .stage_publication("tmp", "blob", original, PublishOptions::DURABLE)
        .unwrap();

    // A SECOND authority handle held from BEFORE the promotion: mutating
    // through it after the rename keeps the inode identical (identity leg
    // passes by construction), isolating the content leg.
    let side_fd = std::sync::Mutex::new(Some(
        std::fs::OpenOptions::new()
            .write(true)
            .open(root_path.join("tmp").join(staged.staging_name()))
            .unwrap(),
    ));
    let expected = sha256_hex(original);
    let expectation = ContentExpectation {
        sha256_hex: &expected,
        budget: ByteBudget::custom("cas-object", 4096),
    };
    let on_boundary = move |name: &str| {
        if name == "save:promoted" {
            use std::io::{Seek, Write};
            let mut fd = side_fd.lock().unwrap().take().expect("fired twice");
            fd.seek(std::io::SeekFrom::Start(0)).unwrap();
            fd.write_all(b"X").unwrap();
            fd.flush().unwrap();
        }
    };
    let options = PublishOptions {
        fsync: true,
        on_boundary: Some(&on_boundary),
        on_pre_promote: None,
        expected_content: Some(expectation),
    };

    let err = staged
        .promote("objects/2c", "deadbeef", options)
        .unwrap_err();
    assert_eq!(err.code, "fs/promote-unverified", "{err}");
    assert_eq!(reason_of(&err), "content");

    // The mutation really happened (same inode, first byte overwritten).
    let published = std::fs::read(root_path.join("objects/2c/deadbeef")).unwrap();
    assert_eq!(&published[..1], b"X");
}

// ---------------------------------------------------------------------------
// Test 4: happy paths — matching expectation promotes; small budget refuses.
// ---------------------------------------------------------------------------

#[test]
fn matching_expected_content_promotes_with_a_receipt() {
    let base = TempDir::new("happy-match");
    let root = StdRootedDir::open(base.path()).unwrap();
    let bytes = b"durable object bytes";
    let expected = sha256_hex(bytes);
    let expectation = ContentExpectation {
        sha256_hex: &expected,
        budget: ByteBudget::custom("cas-object", 4096),
    };
    let staged = root
        .stage_publication("tmp", "blob", bytes, PublishOptions::DURABLE)
        .unwrap();
    let options = PublishOptions {
        fsync: true,
        on_boundary: None,
        on_pre_promote: None,
        expected_content: Some(expectation),
    };
    let outcome = staged.promote("objects/2c", "deadbeef", options).unwrap();
    assert!(outcome.dir_synced);
    assert_eq!(
        std::fs::read(base.path().join("objects/2c/deadbeef")).unwrap(),
        bytes
    );
}

#[test]
fn expected_content_over_budget_refuses_typed_before_reading() {
    let base = TempDir::new("over-budget");
    let root = StdRootedDir::open(base.path()).unwrap();
    let bytes = b"eleven-bytes";
    let expected = sha256_hex(bytes); // correct digest — only the BUDGET fails
    let expectation = ContentExpectation {
        sha256_hex: &expected,
        budget: ByteBudget::custom("cas-object", 4),
    };
    let staged = root
        .stage_publication("tmp", "blob", bytes, PublishOptions::DURABLE)
        .unwrap();
    let options = PublishOptions {
        fsync: true,
        on_boundary: None,
        on_pre_promote: None,
        expected_content: Some(expectation),
    };
    let err = staged
        .promote("objects/2c", "deadbeef", options)
        .unwrap_err();
    assert_eq!(err.code, "fs/budget-exceeded", "{err}");
    assert_eq!(
        err.detail.get("role"),
        Some(&checkpoint_format::JsonValue::from("cas-object"))
    );
    assert_eq!(
        err.detail.get("limit"),
        Some(&checkpoint_format::JsonValue::from(4i64))
    );
}

// ---------------------------------------------------------------------------
// Test 5: root-name swapped at EACH announced boundary.
// ---------------------------------------------------------------------------

#[test]
fn root_swapped_at_every_announced_boundary_never_earns_a_receipt() {
    const BOUNDARIES: [&str; 5] = [
        "save:staging-created",
        "save:staged-synced",
        "save:parent-created",
        "save:promoted",
        "save:dest-synced",
    ];
    for boundary in BOUNDARIES {
        let base = TempDir::new("root-swap-each");
        let root_path = base.path().join("store");
        std::fs::create_dir(&root_path).unwrap();
        let root = StdRootedDir::open(&root_path).unwrap();

        let base_path = base.path().to_path_buf();
        // Record where each swap moved the tree — never re-derive it from
        // the shared counter (parallel tests would interleave increments).
        let swapped: std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let target = boundary;
        let observer_swapped = swapped.clone();
        let observer = move |name: &str| {
            if name == target {
                let moved = swap_root_name(&base_path);
                observer_swapped.lock().unwrap().push(moved);
            }
        };

        let (staged, promote_options) =
            if matches!(boundary, "save:staging-created" | "save:staged-synced") {
                let stage_options = PublishOptions {
                    fsync: true,
                    on_boundary: Some(&observer),
                    on_pre_promote: None,
                    expected_content: None,
                };
                let staged = root
                    .stage_publication("tmp", "blob", b"payload", stage_options)
                    .unwrap();
                let promote_options = PublishOptions {
                    fsync: true,
                    on_boundary: None,
                    on_pre_promote: None,
                    expected_content: None,
                };
                (staged, promote_options)
            } else {
                let stage_options = PublishOptions {
                    fsync: true,
                    on_boundary: None,
                    on_pre_promote: None,
                    expected_content: None,
                };
                let staged = root
                    .stage_publication("tmp", "blob", b"payload", stage_options)
                    .unwrap();
                let promote_options = PublishOptions {
                    fsync: true,
                    on_boundary: Some(&observer),
                    on_pre_promote: None,
                    expected_content: None,
                };
                (staged, promote_options)
            };

        let result = staged.promote("objects/2c", "deadbeef", promote_options);

        // Typed refusal-or-complete: here ALWAYS a typed refusal, and for
        // every boundary it is the root-binding code.
        let err = result.unwrap_err();
        assert_eq!(
            err.code, "fs/root-identity-changed",
            "boundary {boundary}: {err}"
        );

        let swapped_tree = swapped.lock().unwrap().pop().expect("swap recorded");
        if matches!(boundary, "save:staging-created" | "save:staged-synced") {
            // Swapped before promotion began: nothing was ever promoted;
            // the staged file was swept THROUGH AUTHORITY out of the
            // detached tree.
            let leftovers: Vec<_> = std::fs::read_dir(swapped_tree.join("tmp"))
                .expect("detached tmp exists")
                .collect();
            assert!(leftovers.is_empty(), "{boundary}: {leftovers:?}");
            assert!(!swapped_tree.join("objects/2c/deadbeef").exists());
        } else {
            // Bytes WERE published (and, under DURABLE, dir-synced) into
            // the detached tree — present at its address — yet NO receipt:
            // exactly the documented asymmetry.
            assert_eq!(
                std::fs::read(swapped_tree.join("objects/2c/deadbeef")).unwrap(),
                b"payload",
                "boundary {boundary}"
            );
        }
    }
}

#[test]
fn root_swapped_twice_after_dest_sync_still_refuses_the_receipt() {
    let base = TempDir::new("root-swap-twice");
    let root_path = base.path().join("store");
    std::fs::create_dir(&root_path).unwrap();
    let root = StdRootedDir::open(&root_path).unwrap();

    let staged = root
        .stage_publication("tmp", "blob", b"twice-payload", PublishOptions::DURABLE)
        .unwrap();

    let base_path = base.path().to_path_buf();
    // Record BOTH detached trees explicitly (counter re-derivation races
    // with parallel tests).
    let swapped: std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let fired = AtomicUsize::new(0);
    let observer_swapped = swapped.clone();
    let observer = move |name: &str| {
        if name == "save:dest-synced" && fired.fetch_add(1, Ordering::SeqCst) == 0 {
            observer_swapped
                .lock()
                .unwrap()
                .push(swap_root_name(&base_path));
            observer_swapped
                .lock()
                .unwrap()
                .push(swap_root_name(&base_path)); // repeat adversary
        }
    };
    let options = PublishOptions {
        fsync: true,
        on_boundary: Some(&observer),
        on_pre_promote: None,
        expected_content: None,
    };

    let err = staged
        .promote("objects/2c", "deadbeef", options)
        .unwrap_err();
    assert_eq!(err.code, "fs/root-identity-changed", "{err}");

    // The FIRST detached tree (the earlier of the two swaps) holds the
    // durable bytes.
    let first_tree = swapped.lock().unwrap()[0].clone();
    assert_eq!(
        std::fs::read(first_tree.join("objects/2c/deadbeef")).unwrap(),
        b"twice-payload"
    );
}
