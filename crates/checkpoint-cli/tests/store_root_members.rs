//! The members the engine really writes at a store root are all known to
//! salvage: a store that has been through init, save, `ws adopt`, GC and
//! `upgrade --repack` reports no unknown members, and a file dropped into
//! the root is reported.
#![cfg(unix)]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;

use checkpoint_fs::PlatformRootedDir;
use checkpoint_salvage::scan::scan_store;

fn root_members(store: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(store)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_store_the_engine_has_used_has_no_unknown_members_and_a_stray_is_reported() {
    let sb = ws_sandbox::Sandbox::new("root-members");
    let tree = sb.tree("w1");
    sb.adopt(&tree);
    let gc = sb.ckpt(&["gc", "--yes"]);
    assert_eq!(gc.code, 0, "{}{}", gc.stdout, gc.stderr);
    let up = sb.ckpt(&["upgrade", "--repack"]);
    assert_eq!(up.code, 0, "{}{}", up.stdout, up.stderr);

    let members = root_members(&sb.store());
    for expected in [
        "gc",
        "workspaces",
        "heads",
        "records",
        "objects",
        "tmp",
        "journal-pending",
    ] {
        assert!(
            members.iter().any(|m| m == expected),
            "the engine did not write {expected}: {members:?}"
        );
    }
    let root = PlatformRootedDir::open(&sb.store()).unwrap();
    assert_eq!(
        scan_store(&root).unknown_members,
        Vec::<String>::new(),
        "root members: {members:?}"
    );

    fs::write(sb.store().join("stray.txt"), "not ours\n").unwrap();
    let root = PlatformRootedDir::open(&sb.store()).unwrap();
    assert_eq!(scan_store(&root).unknown_members, vec!["stray.txt"]);
}
