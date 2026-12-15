//! A program that has a lease (an oplock) on a file or folder is asked to let
//! go when ckpt opens, deletes or renames it, and Windows waits for its
//! answer. One that never answers must get a refusal, with nothing done, and
//! not a command that hangs; one that answers must not be noticed at all,
//! which is what every verb that shipped before the limit did.

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use checkpoint_format::CheckpointError;
use checkpoint_fs::wait_limit::{limit_waits, LimitedWaits};
use checkpoint_fs::{ByteBudget, ChildName, PublishOptions, ReplaceProbe, WinRootedDir};

#[path = "support/holder.rs"]
mod holder;
mod support;
use holder::{Break, Hold, Holder, Lease};
use support::TempDir;

/// The child's side of [`holder`]: nothing in a normal run.
#[test]
fn holder_child() {
    holder::child(|_| unreachable!());
}

/// The limit is this process's, so one test at a time.
fn alone() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(PoisonError::into_inner)
}

const SHORT: Duration = Duration::from_millis(700);

fn short() -> LimitedWaits {
    limit_waits(SHORT, SHORT)
}

/// `up/tree/sub/file.txt` and `up/tree/empty`.
struct Tree {
    _tmp: TempDir,
    up: PathBuf,
}

impl Tree {
    fn new(tag: &str) -> Tree {
        let tmp = TempDir::new(tag);
        let up = tmp.path().to_path_buf();
        std::fs::create_dir_all(up.join("tree/sub")).unwrap();
        std::fs::create_dir(up.join("tree/empty")).unwrap();
        std::fs::write(up.join("tree/sub/file.txt"), b"content").unwrap();
        Tree { _tmp: tmp, up }
    }

    fn at(&self, rel: &str) -> PathBuf {
        self.up.join(rel)
    }

    fn open(&self, rel: &str) -> WinRootedDir {
        WinRootedDir::open(&self.at(rel)).unwrap()
    }
}

type Step = fn(&Tree) -> Result<(), CheckpointError>;

/// `restore-files` and `load`: look at a file and remove it.
fn guarded_removal(tree: &Tree) -> Result<(), CheckpointError> {
    tree.open("tree")
        .remove_entry_no_xdev_guarded("sub/file.txt", &|_| Ok(()))
}

/// `restore-files`, `load` and `take`: put new content in a file's place.
fn replacement(tree: &Tree) -> Result<(), CheckpointError> {
    tree.open("tree")
        .durable_write_replacing(
            "sub/file.txt",
            b"new",
            None,
            PublishOptions::DURABLE,
            &|_| Ok(()),
        )
        .map(drop)
}

fn read(tree: &Tree) -> Result<(), CheckpointError> {
    tree.open("tree")
        .read_file_bounded("sub/file.txt", ByteBudget::RECORD)
        .map(drop)
}

/// A workspace removal's two ways to unlink a file.
fn workspace_removal(tree: &Tree) -> Result<(), CheckpointError> {
    tree.open("tree/sub")
        .remove_workspace_child(ChildName::Checked("file.txt"))
        .map(drop)
}

fn workspace_removal_guarded(tree: &Tree) -> Result<(), CheckpointError> {
    tree.open("tree/sub")
        .remove_workspace_child_guarded("file.txt", &|_| Ok(()))
        .map(drop)
}

fn workspace_removal_of_a_folder(tree: &Tree) -> Result<(), CheckpointError> {
    tree.open("tree")
        .remove_empty_workspace_child_dir(ChildName::Checked("empty"))
        .map(drop)
}

/// A reclaim: the whole tree to the trash.
fn rename_of_the_tree(tree: &Tree) -> Result<(), CheckpointError> {
    tree.open("").rename_noreplace("tree", "moved")
}

/// What waits for what (measured, DESIGN §17): the step, what is leased, and
/// the leases it breaks.
const STEPS: &[(&str, Step, &str, &[Lease])] = &[
    (
        "guarded removal",
        guarded_removal,
        "tree/sub/file.txt",
        EVERY,
    ),
    ("replacement", replacement, "tree/sub/file.txt", EVERY),
    ("read", read, "tree/sub/file.txt", WRITERS),
    (
        "workspace removal",
        workspace_removal,
        "tree/sub/file.txt",
        EVERY,
    ),
    (
        "guarded workspace removal",
        workspace_removal_guarded,
        "tree/sub/file.txt",
        EVERY,
    ),
    (
        "workspace removal of a folder",
        workspace_removal_of_a_folder,
        "tree/empty",
        FOLDER,
    ),
    (
        "rename above a file",
        rename_of_the_tree,
        "tree/sub/file.txt",
        EVERY,
    ),
    (
        "rename above a folder",
        rename_of_the_tree,
        "tree/sub",
        FOLDER,
    ),
    (
        "rename of the folder itself",
        rename_of_the_tree,
        "tree",
        FOLDER,
    ),
];
const EVERY: &[Lease] = &[
    Lease::Batch,
    Lease::Filter,
    Lease::ReadHandle,
    Lease::ReadWriteHandle,
];
const WRITERS: &[Lease] = &[Lease::Batch, Lease::ReadWriteHandle];
const FOLDER: &[Lease] = &[Lease::ReadHandle];

fn listing(up: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    let mut out = Vec::new();
    let mut folders = vec![up.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            let content = path.is_file().then(|| std::fs::read(&path).unwrap());
            if content.is_none() {
                folders.push(path.clone());
            }
            out.push((path.strip_prefix(up).unwrap().to_path_buf(), content));
        }
    }
    out.sort();
    out
}

#[test]
fn a_program_that_never_answers_gets_a_refusal_and_nothing_is_done() {
    let _alone = alone();
    for (name, step, leased, leases) in STEPS {
        for lease in *leases {
            let what = format!("{name}, {lease:?}");
            let tree = Tree::new("waits-never");
            let before = listing(&tree.up);
            let limited = short();
            let holder = Holder::new(Hold::Lease(*lease, Break::Ignored), &tree.at(leased));
            let started = Instant::now();
            // On a thread of its own, so that a hang is a failure here.
            let error = std::thread::scope(|scope| {
                let (tell, told) = std::sync::mpsc::channel();
                let tree = &tree;
                scope.spawn(move || tell.send(step(tree)));
                let answer = told.recv_timeout(Duration::from_secs(30));
                let waited = started.elapsed();
                // Ends the lease, and with it a step that waits for it.
                holder.release();
                let error = answer
                    .unwrap_or_else(|_| panic!("{what}: hangs"))
                    .expect_err(&what);
                assert!(waited >= SHORT, "{what}: gave up after {waited:?}");
                error
            });
            assert_eq!(error.code, "fs/held-open", "{what}: {error:?}");
            let why = error.detail.get("why").and_then(|why| why.as_str());
            assert_eq!(why, Some("no-answer"), "{what}: {error:?}");
            assert_eq!(listing(&tree.up), before, "{what}");
            drop(limited);
            // And nothing was left behind that stops the step later.
            step(&tree).unwrap_or_else(|e| panic!("{what}: {e:?}"));
        }
    }
}

/// With the limit every verb has (40 seconds), as before there was one.
#[test]
fn a_program_that_answers_is_not_noticed() {
    let _alone = alone();
    for (name, step, leased, leases) in STEPS {
        for lease in *leases {
            let tree = Tree::new("waits-polite");
            let holder = Holder::new(Hold::Lease(*lease, Break::Closes(900)), &tree.at(leased));
            let started = Instant::now();
            step(&tree).unwrap_or_else(|e| panic!("{name}, {lease:?}: {e:?}"));
            let waited = started.elapsed();
            assert!(
                waited > Duration::from_millis(800),
                "{name}, {lease:?}: it did not wait for the holder ({waited:?})"
            );
            holder.release();
        }
    }
}

/// The preflight of a restore asks before anything changes.
#[test]
fn the_replace_probe_calls_a_program_that_never_answers_a_holder() {
    let _alone = alone();
    let tree = Tree::new("waits-probe");
    let root = tree.open("tree");
    for lease in [Lease::Batch, Lease::Filter, Lease::ReadWriteHandle] {
        let limited = short();
        let holder = Holder::new(
            Hold::Lease(lease, Break::Ignored),
            &tree.at("tree/sub/file.txt"),
        );
        assert_eq!(
            root.probe_replace("sub/file.txt").unwrap(),
            Some(ReplaceProbe::HeldOpen),
            "{lease:?}"
        );
        holder.release();
        drop(limited);
        assert_eq!(
            root.probe_replace("sub/file.txt").unwrap(),
            Some(ReplaceProbe::Free),
            "{lease:?}"
        );
    }
}

/// After one wait has run out, the next ones are short: a program may hold
/// thousands of files. Two threads waiting at once are both let go.
#[test]
fn later_waits_are_shorter_and_every_thread_is_watched() {
    let _alone = alone();
    let tree = Tree::new("waits-later");
    std::fs::write(tree.at("tree/sub/other.txt"), b"other").unwrap();
    let files = [tree.at("tree/sub/file.txt"), tree.at("tree/sub/other.txt")];
    let holder = Holder::of_all(
        Hold::Lease(Lease::Batch, Break::Ignored),
        &[&files[0], &files[1]],
    );
    let root = tree.open("tree");
    {
        let _limited = short();
        std::thread::scope(|scope| {
            for rel in ["sub/file.txt", "sub/other.txt"] {
                let root = &root;
                scope.spawn(move || {
                    let error = root.read_file_bounded(rel, ByteBudget::RECORD).unwrap_err();
                    assert_eq!(error.code, "fs/held-open", "{error:?}");
                });
            }
        });
    }
    let _limited = limit_waits(Duration::from_secs(300), SHORT);
    let started = Instant::now();
    root.read_file_bounded("sub/file.txt", ByteBudget::RECORD)
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(60));
    holder.release();
}

/// The limit ends the wait for a program, not work: a call that runs longer
/// than the limit without waiting keeps its answer, and nothing that comes
/// after it on the thread is cancelled.
#[test]
fn a_call_that_is_merely_slow_is_left_alone() {
    let _alone = alone();
    let _limited = limit_waits(Duration::from_millis(100), Duration::from_millis(100));
    let tree = Tree::new("waits-slow");
    let file = tree.at("tree/sub/file.txt");
    let read = checkpoint_fs::wait_limit::bounded(|| {
        let until = Instant::now() + Duration::from_millis(400);
        while Instant::now() < until {
            std::hint::spin_loop();
        }
        std::fs::read(&file)
    });
    // A read that comes after the limit may be ended; it then says so.
    match read {
        Ok(content) => assert_eq!(content, b"content"),
        Err(e) => assert!(checkpoint_fs::wait_limit::is_held_up(&e), "{e:?}"),
    }
    for _ in 0..200 {
        assert_eq!(std::fs::read(&file).unwrap(), b"content");
    }
}
