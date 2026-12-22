//! The members the engine really writes at a store root are the ones
//! docs/STORE-FORMAT.md lists: a store that has been through init, save,
//! `ws adopt`, GC and `upgrade --repack` has no other, and a file or folder
//! somebody drops into the root harms nothing and is left alone.
#![cfg(unix)]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;

/// Every member of the layout table in docs/STORE-FORMAT.md section 2.
const DOCUMENTED: [&str; 15] = [
    "store.json",
    "current-head.json",
    "heads",
    "records",
    "objects",
    "tmp",
    "journal.jsonl",
    "journal-pending",
    "quarantine",
    "lock.guard",
    "lock.json",
    "restore",
    "gc",
    "cache",
    "workspaces",
];

fn root_members(store: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(store)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_used_store_has_only_the_documented_members_and_a_stray_is_harmless() {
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
    for member in &members {
        assert!(
            DOCUMENTED.contains(&member.as_str()),
            "{member}: {members:?}"
        );
    }

    fs::write(sb.store().join("notes.txt"), "not ours\n").unwrap();
    fs::create_dir(sb.store().join("backup-dir")).unwrap();
    fs::write(sb.store().join("backup-dir/x"), "x").unwrap();
    let verify = sb.ckpt(&["verify"]);
    assert_eq!(verify.code, 0, "{}{}", verify.stdout, verify.stderr);
    let gc = sb.ckpt(&["gc", "--yes"]);
    assert_eq!(gc.code, 0, "{}{}", gc.stdout, gc.stderr);
    assert_eq!(
        fs::read(sb.store().join("notes.txt")).unwrap(),
        b"not ours\n"
    );
    assert_eq!(fs::read(sb.store().join("backup-dir/x")).unwrap(), b"x");
}
