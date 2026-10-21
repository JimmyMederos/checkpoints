//! Salvage reports the members of the store root it does not know. It lists
//! the root through the rooted authority; an unknown file or directory is
//! evidence for the operator, never damage.

mod support;

use checkpoint_fs::PlatformRootedDir;
use checkpoint_salvage::scan::scan_store;
use support::*;

#[test]
fn strays_in_the_store_root_are_reported_and_are_not_damage() {
    let store = TempDir::new("unknown-strays");
    mint_store(store.path());
    write_member(store.path(), "notes.txt", b"left by hand\n");
    write_member(store.path(), "backup-dir/x", b"x");
    let root = PlatformRootedDir::open(store.path()).expect("open store");
    let scan = scan_store(&root);
    assert_eq!(scan.unknown_members, vec!["backup-dir", "notes.txt"]);
}

#[test]
fn every_member_the_engine_writes_at_the_root_is_known() {
    let store = TempDir::new("unknown-known");
    mint_store(store.path());
    // The names the engine creates directly under a store root: the
    // registry of adopted workspaces, GC run receipts, the lock file and
    // its guard, the restore intent, quarantine, the stat cache, staging.
    for dir in ["workspaces", "gc", "restore", "quarantine", "cache", "tmp"] {
        write_member(store.path(), &format!("{dir}/member"), b"x");
    }
    for file in ["lock.json", "lock.guard"] {
        write_member(store.path(), file, b"{}");
    }
    let root = PlatformRootedDir::open(store.path()).expect("open store");
    let scan = scan_store(&root);
    assert_eq!(scan.unknown_members, Vec::<String>::new());
}
