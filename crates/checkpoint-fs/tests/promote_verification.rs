//! Post-promote verification: the rename is not a receipt.
//!
//! Killing test for the `M2` mutation
//! ("skip post-promote verification").
//!
//! [`StagedPublication::promote`] acquires and identity-witnesses the
//! destination shard BEFORE the rename; an attacker can therefore still swap
//! the shard NAME in the acquisition-to-rename window. The rename itself
//! stays contained — it lands IN THE PINNED destination inode (rename(2)
//! never follows a dirfd-relative resolution) — so the bytes are whole, but
//! they are UNREACHABLE at their address. The post-promote verification
//! re-derives the destination through the root handle and refuses typed
//! `fs/promote-unverified` when the fresh walk disagrees with the handle the
//! rename ran through.
//!
//! The race is injected through the TEST-ONLY `PublishOptions::on_pre_promote`
//! hook (production never sets it), which fires exactly between destination
//! acquisition and the rename. Under the mutation — verification skipped —
//! this scenario returns `Ok` with a success receipt for invisible bytes,
//! so the test turns RED.
//!
//! Why the swap-in is a FRESH REAL DIRECTORY rather than a symlink: a
//! symlinked shard name is refused earlier, at the no-follow walk itself
//! (`fs/type-mismatch`, covered by existing tests); a same-named fresh
//! directory passes every walk and can ONLY be caught by the identity
//! comparison — precisely the guard under test.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_fs::{PublishOptions, StdRootedDir};
use support::TempDir;

static COUNTER: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "test-directory-sync")]
#[test]
fn same_parent_promotion_syncs_the_directory_once() {
    use checkpoint_fs::directory_sync_test::observe;
    use std::sync::Arc;

    let base = TempDir::new("promote-same-parent");
    let root = StdRootedDir::open(base.path()).unwrap();
    let staged = root
        .stage_publication("tmp", "blob", b"staged bytes", PublishOptions::DURABLE)
        .unwrap();
    let tmp_id = root.open_child_root("tmp").unwrap().identity();
    let syncs = Arc::new(AtomicU64::new(0));
    let observed = Arc::clone(&syncs);
    let _hook = observe(move |dir| {
        if dir == tmp_id {
            observed.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    });
    assert!(
        staged
            .promote("tmp", "final", PublishOptions::DURABLE)
            .unwrap()
            .dir_synced
    );
    assert_eq!(syncs.load(Ordering::Relaxed), 1);
}

/// Swap the destination shard directory right before the rename: move the
/// real shard aside under a new name (keeping its inode, now detached from
/// the store's address space) and plant a fresh, empty directory at the
/// shard name.
fn swap_shard_away(root_path: &Path, shard_rel: &str) {
    let moved = root_path.join(format!(
        "{}.swapped-away-{}",
        shard_rel.replace('/', "-"),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::rename(root_path.join(shard_rel), &moved).expect("rename real shard away");
    std::fs::create_dir_all(root_path.join(shard_rel)).expect("plant decoy shard");
}

#[test]
fn shard_swapped_between_acquisition_and_rename_refuses_the_receipt() {
    let base = TempDir::new("promote-verify-swap");
    let root = StdRootedDir::open(base.path()).unwrap();

    // Outside sentinel: bytes a redirected promotion must never touch.
    let outside = TempDir::new("promote-verify-outside");
    std::fs::write(outside.path().join("sentinel"), b"untouched").unwrap();

    // Stage first (the swap must land AFTER acquisition, i.e. inside the
    // pre-promote window, not before staging).
    let staged = root
        .stage_publication("tmp", "blob", b"in-flight bytes", PublishOptions::DURABLE)
        .unwrap();

    let root_path = base.path().to_path_buf();
    let options = PublishOptions {
        fsync: true,
        on_boundary: None,
        on_pre_promote: Some(&move || swap_shard_away(&root_path, "objects/2c")),
        expected_content: None,
    };

    // The promote must NOT return a receipt: the renamed bytes are not
    // visible at their address through a fresh authority walk.
    let err = staged
        .promote("objects/2c", "deadbeef", options)
        .unwrap_err();
    assert_eq!(err.code, "fs/promote-unverified", "{err}");

    // The decoy shard is EMPTY: the rename did NOT follow the swapped name
    // onto the planted directory.
    let decoy_entries: Vec<String> = std::fs::read_dir(base.path().join("objects/2c"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(decoy_entries.is_empty(), "{decoy_entries:?}");

    // ATOMICITY FACT (documented): the rename DID complete — into the pinned
    // original shard inode, which the swap detached from its name. The bytes
    // are whole in that detached copy; they simply hold NO address the store
    // vouches for, which is why no receipt may be issued.
    let detached = base.path().join(format!(
        "objects-2c.swapped-away-{}",
        COUNTER.load(Ordering::Relaxed) - 1
    ));
    assert_eq!(
        std::fs::read(detached.join("deadbeef")).unwrap(),
        b"in-flight bytes",
        "the rename must have completed into the swapped-away inode"
    );

    // Failure sweep: the staging name is gone through authority; tmp/ is
    // empty even though the rename already consumed the file.
    let leftovers: Vec<String> = std::fs::read_dir(base.path().join("tmp"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    // Nothing escaped outside.
    assert_eq!(
        std::fs::read(outside.path().join("sentinel")).unwrap(),
        b"untouched"
    );
}
