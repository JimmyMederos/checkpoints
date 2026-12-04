//! [`RootedDir::ancestor_identities`]: a held directory's ancestry, read by
//! opening `..` from the handle, describes the directory that was opened
//! even after its path is renamed or replaced.
#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use checkpoint_fs::StdRootedDir;
use support::TempDir;

fn identity(path: &std::path::Path) -> checkpoint_fs::HandleIdentity {
    StdRootedDir::open(path).unwrap().identity()
}

#[test]
fn the_ancestry_names_every_parent_up_to_the_filesystem_root() {
    let base = TempDir::new("ancestry-chain");
    let deep = base.path().join("a").join("b");
    std::fs::create_dir_all(&deep).unwrap();
    let held = StdRootedDir::open(&deep).unwrap();
    let ancestors = held
        .ancestor_identities()
        .unwrap()
        .expect("unix opens `..`");
    assert_eq!(ancestors[0], identity(&base.path().join("a")));
    assert_eq!(ancestors[1], identity(base.path()));
    assert_eq!(
        *ancestors.last().unwrap(),
        identity(std::path::Path::new("/"))
    );
    assert!(!ancestors.contains(&held.identity()));
}

#[test]
fn the_ancestry_follows_the_held_directory_not_its_old_path() {
    let base = TempDir::new("ancestry-moved");
    let store = base.path().join("store");
    let inside = store.join("inside");
    std::fs::create_dir_all(&inside).unwrap();
    let outside = base.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let store_identity = identity(&store);
    let held = StdRootedDir::open(&inside).unwrap();
    // The held directory moves out of the store, and an unrelated directory
    // takes its old name: the ancestry describes where the held one now is.
    std::fs::rename(&inside, outside.join("inside")).unwrap();
    std::fs::create_dir(&inside).unwrap();
    let ancestors = held.ancestor_identities().unwrap().unwrap();
    assert_eq!(ancestors[0], identity(&outside));
    assert!(!ancestors.contains(&store_identity));
    // And the other way round: a directory moved into the store is inside it.
    let moved_in = StdRootedDir::open(&outside).unwrap();
    std::fs::rename(&outside, store.join("outside")).unwrap();
    let ancestors = moved_in.ancestor_identities().unwrap().unwrap();
    assert_eq!(ancestors[0], store_identity);
}

/// An ancestor the user may enter but not list (mode 0711): its identity is
/// still read, on Linux without read permission at all.
#[cfg(target_os = "linux")]
#[test]
fn an_ancestor_that_cannot_be_listed_is_still_named() {
    use std::os::unix::fs::PermissionsExt;
    let base = TempDir::new("ancestry-0711");
    let gate = base.path().join("gate");
    let inside = gate.join("inside");
    std::fs::create_dir_all(&inside).unwrap();
    let gate_identity = identity(&gate);
    std::fs::set_permissions(&gate, std::fs::Permissions::from_mode(0o111)).unwrap();
    let held = StdRootedDir::open(&inside);
    let ancestors = held.as_ref().map(|h| h.ancestor_identities());
    std::fs::set_permissions(&gate, std::fs::Permissions::from_mode(0o755)).unwrap();
    let ancestors = ancestors.unwrap().unwrap().unwrap();
    assert_eq!(ancestors[0], gate_identity);
}
