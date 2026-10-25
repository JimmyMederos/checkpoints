//! Index-derived tree ids may avoid output allocation, never validation of
//! the stored tree objects. Exercise both root and matching-subtree shortcuts.
#![cfg(target_os = "linux")]

mod common;

use checkpoint_gitread::{Reason, StatusOptions};
use common::*;

fn damaged_tree_is_refused(tree: &str, remove: bool) {
    assert!(have_git(), "these regression tests require trusted git");
    for staged_sibling in [false, true] {
        let scratch = Scratch::new("tree-validation");
        let root = scratch.path();
        assert!(git(root, &["init", "-q", "-b", "main"]).is_some());
        std::fs::create_dir_all(root.join("dir/deep")).unwrap();
        for (path, bytes) in [
            ("sibling", "root bytes\n"),
            ("dir/file", "directory bytes\n"),
            ("dir/deep/file", "nested bytes\n"),
        ] {
            std::fs::write(root.join(path), bytes).unwrap();
        }
        assert!(git(root, &["add", "."]).is_some());
        assert!(git(root, &["commit", "-qm", "fixture"]).is_some());
        if staged_sibling {
            std::fs::write(root.join("sibling"), "staged bytes\n").unwrap();
            assert!(git(root, &["add", "sibling"]).is_some());
            // Leave a staged version not held by the working tree.
            std::fs::write(root.join("sibling"), "later bytes\n").unwrap();
        }
        // Positive controls also ensure every generated fixture is usable.
        let before = open_repo(root).unwrap();
        let staged_answer = before.head_vs_index().unwrap();
        let (changes, conflicts) = &*staged_answer;
        assert!(conflicts.is_empty());
        assert_eq!(changes.len(), usize::from(staged_sibling));
        let status = before.status(StatusOptions::default()).unwrap();
        assert_eq!(&status.staged, changes);
        let divergent = before.staged_divergent().unwrap();
        assert_eq!(divergent.len(), usize::from(staged_sibling));
        if staged_sibling {
            assert_eq!(changes[0].path, b"sibling");
            assert_eq!(divergent[0].path, b"sibling");
        }
        drop(before);

        let oid = git_text(root, &["rev-parse", tree]).unwrap();
        let oid = oid.trim();
        assert_eq!(oid.len(), 40);
        assert!(oid.bytes().all(|b| b.is_ascii_hexdigit()));
        let object = root.join(".git/objects").join(&oid[..2]).join(&oid[2..]);
        assert!(object.is_file(), "fixture must use a loose tree");
        let expected = if remove {
            std::fs::remove_file(&object).unwrap();
            Reason::MissingObject
        } else {
            // Replace only this generated fixture's object, without depending
            // on Git's read-only loose-object permission bits.
            std::fs::remove_file(&object).unwrap();
            std::fs::write(&object, b"not a zlib object").unwrap();
            Reason::CorruptObject
        };
        let context = format!("tree={tree} remove={remove} staged={staged_sibling}");
        assert_eq!(
            open_repo(root).unwrap().head_vs_index().unwrap_err().reason,
            expected,
            "head_vs_index: {context}"
        );
        assert_eq!(
            open_repo(root)
                .unwrap()
                .status(StatusOptions::default())
                .unwrap_err()
                .reason,
            expected,
            "status: {context}"
        );
        assert_eq!(
            open_repo(root)
                .unwrap()
                .staged_divergent()
                .unwrap_err()
                .reason,
            expected,
            "staged_divergent: {context}"
        );
    }
}

#[test]
fn missing_matching_root() {
    damaged_tree_is_refused("HEAD^{tree}", true);
}

#[test]
fn corrupt_matching_root() {
    damaged_tree_is_refused("HEAD^{tree}", false);
}

#[test]
fn missing_matching_subtree() {
    damaged_tree_is_refused("HEAD:dir", true);
}

#[test]
fn corrupt_matching_subtree() {
    damaged_tree_is_refused("HEAD:dir", false);
}

#[test]
fn missing_descendant_of_matching_subtree() {
    damaged_tree_is_refused("HEAD:dir/deep", true);
}

#[test]
fn corrupt_descendant_of_matching_subtree() {
    damaged_tree_is_refused("HEAD:dir/deep", false);
}
