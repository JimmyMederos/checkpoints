//! `RootedDir::tree_changes` against real NTFS entries: when a tree last
//! changed, which no program can set back without being seen (DESIGN B8).

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use checkpoint_fs::wait_limit::{within, Limits};
use checkpoint_fs::{windows_directory_shared_with, TreeChanges, WinRootedDir};

#[path = "support/holder.rs"]
mod holder;
mod support;
use holder::{Break, Hold, Holder, Lease};
use support::bindlink::bind_or_skip;
use support::TempDir;

#[test]
fn holder_child() {
    holder::child(|_| unreachable!());
}

/// 2001-09-09, in 100 ns since 1601.
const LONG_AGO: i64 = 126_444_736_000_000_000;

fn look(tree: &Path) -> TreeChanges {
    let found = WinRootedDir::open(tree).unwrap().tree_changes(4);
    assert_eq!(found.unread.entries, 0, "{:?}", found.unread);
    assert_eq!(found.foreign.entries, 0, "{:?}", found.foreign);
    found
}

const ENTRIES: [&str; 6] = [
    "a.txt",
    "src",
    "src/b.txt",
    "src/deep",
    "src/deep/c.txt",
    "src/deep/d.txt",
];

fn tree(tag: &str) -> (TempDir, PathBuf) {
    let tmp = TempDir::new(tag);
    let tree = tmp.path().join("tree");
    std::fs::create_dir_all(tree.join("src/deep")).unwrap();
    for file in ["a.txt", "src/b.txt", "src/deep/c.txt", "src/deep/d.txt"] {
        std::fs::write(tree.join(file), "x").unwrap();
    }
    (tmp, tree)
}

fn all_old(tree: &Path) {
    for entry in ENTRIES {
        if tree.join(entry).exists() {
            holder::set_all_times(&tree.join(entry), LONG_AGO);
        }
    }
    holder::set_all_times(tree, LONG_AGO);
}

fn highest(found: &TreeChanges) -> i64 {
    let (top, below) = (found.top.usn.as_ref(), found.below.usn.as_ref());
    top.unwrap().0.max(below.unwrap().0)
}

fn is_old(at: SystemTime) -> bool {
    at < SystemTime::now() - Duration::from_secs(3600)
}

/// The times of a tree can all be made to say anything. The number of the
/// last change goes up with each of those changes too, and is never above what
/// the journal had reached.
#[test]
fn times_set_back_do_not_set_back_the_number_of_the_change() {
    let (_tmp, tree) = tree("changes-back");
    let first = look(&tree);
    assert_eq!(first.entries, 7);
    assert_eq!(first.unnumbered.entries, 0, "{:?}", first.unnumbered);
    let reached = first
        .journal
        .expect("the test volume is NTFS with a change journal");
    assert!(highest(&first) < reached.next_usn);
    assert!(!is_old(first.below.change.as_ref().unwrap().0));

    all_old(&tree);
    let aged = look(&tree);
    for part in [&aged.top, &aged.below] {
        assert!(is_old(part.change.as_ref().unwrap().0), "{part:?}");
    }
    assert!(highest(&aged) >= reached.next_usn);
    let quiet = aged.journal.unwrap();
    assert_eq!(quiet.id, reached.id);

    // Left alone, nothing moves; a write with its times set back does.
    assert!(highest(&look(&tree)) < quiet.next_usn);
    std::fs::write(tree.join("src/deep/c.txt"), "y").unwrap();
    all_old(&tree);
    let after = look(&tree);
    assert!(is_old(after.below.change.as_ref().unwrap().0));
    assert!(highest(&after) >= quiet.next_usn);
}

/// What is gone cannot be asked. Its folder changed.
#[test]
fn a_deleted_child_is_seen_in_its_folder() {
    for (gone, folder, top) in [
        ("src/deep/d.txt", "src/deep", false),
        ("a.txt", "", true),
        ("src/deep", "src", false),
    ] {
        let (_tmp, tree) = tree("changes-deleted");
        all_old(&tree);
        let before = look(&tree).journal.unwrap();
        let path = tree.join(gone);
        if path.is_dir() {
            std::fs::remove_dir_all(&path).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
        let found = look(&tree);
        let part = if top { &found.top } else { &found.below };
        let (at, changed) = part.change.clone().unwrap();
        assert!(!is_old(at), "{gone}: {part:?}");
        assert_eq!(changed, if top { "." } else { folder }, "{gone}");
        // And with the folder's time set back, by its number.
        let folder = match folder {
            "" => tree.clone(),
            folder => tree.join(folder),
        };
        holder::set_all_times(&folder, LONG_AGO);
        let found = look(&tree);
        let part = if top { &found.top } else { &found.below };
        assert!(is_old(part.change.as_ref().unwrap().0), "{gone}");
        assert!(highest(&found) >= before.next_usn, "{gone}");
    }
}

/// The top's write time moves when a child comes or goes, and stays when the
/// folder itself is renamed: what comes and goes at the top just before a move
/// is seen after it.
#[test]
fn the_tops_write_time_tells_of_its_children_and_not_of_its_move() {
    let (tmp, tree) = tree("changes-top");
    all_old(&tree);
    let before = look(&tree).top_written.unwrap();
    assert!(is_old(before));
    let moved = tmp.path().join("moved");
    std::fs::rename(&tree, &moved).unwrap();
    let after = look(&moved);
    assert_eq!(after.top_written, Some(before));
    assert!(!is_old(after.top.change.unwrap().0), "the move changed it");
    std::fs::write(moved.join("a.txt"), "other bytes").unwrap();
    std::fs::remove_file(moved.join("src/deep/d.txt")).unwrap();
    assert_eq!(look(&moved).top_written, Some(before));
    std::fs::write(moved.join("new.txt"), "").unwrap();
    std::fs::remove_file(moved.join("new.txt")).unwrap();
    assert!(!is_old(look(&moved).top_written.unwrap()));
}

/// The walk stays in the tree: a link counts as itself, and what is behind it
/// may change as it likes.
#[test]
fn a_link_is_asked_itself_and_never_followed() {
    let (tmp, tree) = tree("changes-links");
    let outside = tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("theirs.txt"), "x").unwrap();
    std::os::windows::fs::symlink_file(outside.join("theirs.txt"), tree.join("file")).unwrap();
    std::os::windows::fs::symlink_dir(&outside, tree.join("folder")).unwrap();
    let made = Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .args([tree.join("junction"), outside.clone()])
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    all_old(&tree);
    for link in ["file", "folder", "junction"] {
        holder::set_all_times(&tree.join(link), LONG_AGO);
    }
    let before = look(&tree);
    assert_eq!(before.entries, 10);
    std::fs::write(outside.join("theirs.txt"), "changed").unwrap();
    std::fs::write(outside.join("new.txt"), "new").unwrap();
    let after = look(&tree);
    assert_eq!(after.entries, 10);
    assert!(is_old(after.below.change.as_ref().unwrap().0));
    assert_eq!(highest(&after), highest(&before));
}

/// What cannot be looked at is said, and so is another account's; the rest is
/// looked at all the same.
#[test]
fn what_is_not_known_is_said() {
    let (tmp, tree) = tree("changes-unread");
    let icacls = |path: &Path, args: &[&str]| {
        let out = Command::new("icacls")
            .arg(path)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    icacls(&tree.join("a.txt"), &["/setowner", "*S-1-5-18"]);
    icacls(&tree.join("src/deep"), &["/deny", "*S-1-1-0:(RD)"]);
    let found = WinRootedDir::open(&tree).unwrap().tree_changes(4);
    icacls(&tree.join("src/deep"), &["/remove:d", "*S-1-1-0"]);
    assert_eq!(found.foreign.entries, 1, "{:?}", found.foreign);
    let expected = ("a.txt".to_string(), "S-1-5-18".to_string());
    assert_eq!(found.foreign.sample, [expected]);
    assert_eq!(found.unread.entries, 1, "{:?}", found.unread);
    assert_eq!(found.unread.sample[0].0, "src/deep");
    assert_eq!(found.entries, 5);

    // Behind a bind link is somebody else's folder.
    let outside = tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("theirs.txt"), "x").unwrap();
    std::fs::create_dir(tree.join("bound")).unwrap();
    let Some(_link) = bind_or_skip(&tree.join("bound"), &outside, false) else {
        return;
    };
    let found = WinRootedDir::open(&tree).unwrap().tree_changes(4);
    assert_eq!(found.unread.entries, 1, "{:?}", found.unread);
    assert!(found.unread.sample[0].0.starts_with("bound"), "{found:?}");
}

/// Reading who owns a file asks a program with a lease on it to let go, and
/// Windows waits for that. One that never answers leaves its file unread, and
/// the walk ends.
#[test]
fn a_program_that_never_lets_go_leaves_its_file_unread() {
    let limits = Limits {
        one: Duration::from_millis(300),
        all: Duration::from_millis(900),
    };
    let (_tmp, tree) = tree("changes-lease");
    let leases = [
        Lease::Batch,
        Lease::Filter,
        Lease::ReadHandle,
        Lease::ReadWriteHandle,
    ];
    for lease in leases {
        for (at_break, answers) in [(Break::Ignored, false), (Break::Closes(50), true)] {
            let file = tree.join("src/deep/c.txt");
            let program = Holder::new(Hold::Lease(lease, at_break), &file);
            let path = tree.clone();
            let (tell, told) = std::sync::mpsc::channel();
            // The limits are one thread's: one worker.
            std::thread::spawn(move || {
                let root = WinRootedDir::open(&path).unwrap();
                let started = Instant::now();
                let found = within(limits, || root.tree_changes(1));
                let owner = within(limits, || root.owner_sid("src/deep/c.txt"));
                // So does the list of who may use it.
                let file = path.join("src/deep/c.txt");
                let rights = within(limits, || windows_directory_shared_with(&file));
                let rights = rights.map(drop).map_err(|e| e.kind());
                tell.send((found, owner, rights, started.elapsed()))
                    .unwrap();
            });
            let told = told.recv_timeout(Duration::from_secs(30));
            program.release();
            let (found, owner, rights, took) =
                told.unwrap_or_else(|_| panic!("{lease:?} {at_break:?}: hangs"));
            eprintln!(
                "{lease:?} {at_break:?}: {} unread, after {took:?}",
                found.unread.entries
            );
            let unread: Vec<_> = found
                .unread
                .sample
                .iter()
                .map(|(path, e)| (path.as_str(), e.code))
                .collect();
            if unread.is_empty() {
                assert_eq!(found.entries, 7);
                owner.unwrap().unwrap();
                assert_eq!(rights, Ok(()), "{lease:?}");
            } else {
                assert!(!answers, "{lease:?}: {unread:?}");
                assert_eq!(unread, [("src/deep/c.txt", "fs/held-open")]);
                assert_eq!(owner.unwrap_err().code, "fs/held-open");
                assert_eq!(rights, Err(std::io::ErrorKind::TimedOut));
            }
        }
    }
}
