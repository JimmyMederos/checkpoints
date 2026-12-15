//! `ws reclaim` and an interrupted restore into the workspace (PR #4 review 1,
//! item 2; HAZARDS R7).

use std::fs;
use std::path::Path;

use super::{blocker_codes, files_under, json, link_dir, write, Sandbox};

/// A restore of the project's `main` into the workspace (or a directory in it)
/// that was killed part way, so its record is in the project's store.
fn interrupt_a_restore_into(sb: &Sandbox, root: &Path) {
    let out = sb.ckpt_crash(
        "restore:mid-write",
        &[
            "restore-files",
            "main",
            "--root",
            root.to_str().unwrap(),
            "--accept-different-root",
            "--yes",
            "--confirm-unusual",
        ],
    );
    assert_ne!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(sb.store().join("restore/restore-intent.json").exists());
}

/// The reviewer's repro: reclaiming a workspace that a restore was interrupted
/// in deleted the directory and left the record pointing at nothing, blocking
/// `ckpt save` and every restore from the store for good. It now refuses, in
/// the dry run too, naming the record, the commands that resolve it and the
/// by-hand step; once the restore is resolved the reclaim goes ahead.
#[test]
fn a_workspace_with_an_interrupted_restore_in_it_is_not_reclaimed() {
    for inside in [false, true] {
        let sb = Sandbox::new(if inside {
            "restore-below"
        } else {
            "restore-in"
        });
        let tree = sb.tree("alpha");
        sb.adopt(&tree);
        let root = if inside {
            let sub = tree.join("sub");
            write(&tree, "sub/keep.txt", "keep\n");
            sub
        } else {
            tree.clone()
        };
        interrupt_a_restore_into(&sb, &root);
        write(&tree, "precious.txt", "written after the failure\n");
        let before = files_under(&tree);

        let doc = json(&sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]));
        assert!(
            blocker_codes(&doc).contains(&"ws/restore-interrupted-here".to_string()),
            "inside={inside}: {:?}",
            blocker_codes(&doc)
        );
        let refused = sb.ckpt(&["ws", "reclaim", "alpha", "--yes"]);
        assert_ne!(refused.code, 0, "{}", refused.stdout);
        assert!(
            refused.stderr.contains("ws/restore-interrupted-here"),
            "{}",
            refused.stderr
        );
        // Names the record, what resolves it and the by-hand step.
        assert!(
            refused.stderr.contains("restore-intent.json"),
            "{}",
            refused.stderr
        );
        assert!(
            refused.stderr.contains("restore-files --abort"),
            "{}",
            refused.stderr
        );
        assert!(refused.stderr.contains("rename"), "{}", refused.stderr);
        assert_eq!(files_under(&tree), before, "nothing was touched");
        assert!(!sb.ws_dir().join(".ckpt-trash").exists());

        // Resolve the restore; the reclaim then goes ahead.
        let abort = sb.ckpt(&[
            "restore-files",
            "--abort",
            "--accept-different-root",
            "--yes",
            "--confirm-unusual",
        ]);
        assert_eq!(abort.code, 0, "{}{}", abort.stdout, abort.stderr);
        let doc = json(&sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]));
        assert!(
            !blocker_codes(&doc).contains(&"ws/restore-interrupted-here".to_string()),
            "{:?}",
            blocker_codes(&doc)
        );
    }
}

/// PR #4 review 2, mutation L6. The blocker compares the directory the record
/// names (spelled as the restore found it: symlinks resolved) with the
/// workspace's registered path. The registry stores that path resolved too, but
/// a directory above the workspace can become a link LATER: the registered path
/// then reaches the same directory by a different spelling. Without resolving
/// it again, the record is not seen to be inside the workspace and the reclaim
/// deletes the directory the restore needs.
#[test]
fn an_interrupted_restore_is_found_when_the_workspace_is_now_reached_through_a_link() {
    let sb = Sandbox::new("restore-via-link");
    let tree = sb.tree("alpha");
    sb.adopt(&tree);
    // The directory holding the workspaces moves and a link takes its place.
    let moved = sb.0.join("ws-moved");
    fs::rename(sb.ws_dir(), &moved).unwrap();
    link_dir(&moved, &sb.ws_dir());
    let real_root = moved.join("alpha");
    interrupt_a_restore_into(&sb, &real_root);

    let doc = json(&sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]));
    assert!(
        blocker_codes(&doc).contains(&"ws/restore-interrupted-here".to_string()),
        "the registered path {} reaches the restored directory {} only through the link: {:?}",
        tree.display(),
        real_root.display(),
        blocker_codes(&doc)
    );
}

/// A record for a directory that is NOT in the workspace does not stop its
/// reclaim, and neither does a finished restore.
#[test]
fn a_restore_record_elsewhere_or_finished_does_not_block_a_reclaim() {
    let sb = Sandbox::new("restore-elsewhere");
    let tree = sb.tree("alpha");
    sb.adopt(&tree);
    let other = sb.ws_dir().join("other");
    fs::create_dir_all(&other).unwrap();
    interrupt_a_restore_into(&sb, &other);
    let doc = json(&sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]));
    assert!(
        !blocker_codes(&doc).contains(&"ws/restore-interrupted-here".to_string()),
        "{:?}",
        blocker_codes(&doc)
    );
}
