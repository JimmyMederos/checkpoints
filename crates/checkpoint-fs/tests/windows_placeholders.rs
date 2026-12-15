//! Cloud placeholders in a workspace removal: deleting one deletes it in the
//! cloud, and Windows may show one to a program as an ordinary file. So
//! whatever a removal begins with has this process shown them first, and what
//! deletes asks the very handle it deletes with.
//!
//! In a binary of its own: how placeholders are shown is the process's, and
//! so is the environment.

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, PoisonError};

use checkpoint_fs::{ByteBudget, ChildName, HolderOptions, RemovalCheck, WinRootedDir};
use windows_sys::Wdk::Storage::FileSystem::{
    RtlQueryProcessPlaceholderCompatibilityMode, RtlSetProcessPlaceholderCompatibilityMode,
};

mod support;
use support::TempDir;

/// PHCM_DISGUISE_PLACEHOLDER: what Windows may give a program it does not know.
const DISGUISED: i8 = 1;
/// PHCM_EXPOSE_PLACEHOLDERS.
const EXPOSED: i8 = 2;

fn mode() -> i8 {
    // SAFETY: reads this process's own setting.
    unsafe { RtlQueryProcessPlaceholderCompatibilityMode() }
}

/// The mode is the process's, so one test at a time.
fn disguised() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    let alone = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    disguise();
    alone
}

fn disguise() {
    // SAFETY: takes a value and changes only this process's own setting.
    unsafe { RtlSetProcessPlaceholderCompatibilityMode(DISGUISED) };
    assert_eq!(mode(), DISGUISED);
}

fn options() -> HolderOptions {
    HolderOptions {
        workers: 2,
        ..HolderOptions::default()
    }
}

/// `a.txt`, `empty/` and `full/b.txt`.
fn tree(tag: &str) -> (TempDir, WinRootedDir) {
    let tmp = TempDir::new(tag);
    for folder in ["empty", "full"] {
        std::fs::create_dir(tmp.path().join(folder)).unwrap();
    }
    for file in ["a.txt", "full/b.txt"] {
        std::fs::write(tmp.path().join(file), "mine").unwrap();
    }
    let root = WinRootedDir::open(tmp.path()).unwrap();
    (tmp, root)
}

type Step = fn(&WinRootedDir);

const REMOVALS: &[(&str, Step)] = &[
    ("root check", |dir| dir.check_workspace_root().unwrap()),
    ("folder check", |dir| dir.check_workspace_dir().unwrap()),
    ("open a child", |dir| {
        drop(
            dir.open_workspace_child(ChildName::Checked("full"))
                .unwrap(),
        )
    }),
    ("remove a file", |dir| {
        dir.remove_workspace_child(ChildName::Checked("a.txt"))
            .unwrap();
    }),
    ("remove a file it compared", |dir| {
        dir.remove_workspace_child_guarded("a.txt", &|_| Ok(()))
            .unwrap();
    }),
    ("remove a folder", |dir| {
        let empty = ChildName::Checked("empty");
        dir.remove_empty_workspace_child_dir(empty).unwrap();
    }),
    // Nothing has been opened yet when there is nothing to open.
    ("open no child", |dir| {
        assert!(dir
            .open_workspace_child(ChildName::Checked("gone"))
            .is_err());
    }),
    ("look at a child", |dir| {
        let gone = ChildName::Checked("gone");
        assert_eq!(dir.workspace_child_metadata(gone).unwrap(), None);
    }),
    ("remove no file", |dir| {
        dir.remove_workspace_child(ChildName::Checked("gone"))
            .unwrap();
    }),
    ("remove no file it compared", |dir| {
        dir.remove_workspace_child_guarded("gone", &|_| Ok(()))
            .unwrap();
    }),
    ("survey", |dir| drop(dir.survey_for_removal(&|_| false, 2))),
    ("holder scan", |dir| drop(dir.holders(options()))),
    ("removal blockers", |dir| {
        drop(dir.removal_blockers(options()))
    }),
];

#[test]
fn everything_a_removal_begins_with_is_shown_placeholders() {
    let _alone = disguised();
    for (name, step) in REMOVALS {
        let (_tmp, root) = tree("placeholders-shown");
        disguise();
        step(&root);
        assert_eq!(mode(), EXPOSED, "{name}");
    }
}

/// What the commands that shipped before see of a tree is what it was.
#[test]
fn nothing_else_changes_how_placeholders_are_shown() {
    let _alone = disguised();
    let (_tmp, root) = tree("placeholders-others");
    root.read_file_bounded("a.txt", ByteBudget::RECORD).unwrap();
    root.read_dir("full").unwrap();
    root.probe_replace("a.txt").unwrap();
    root.remove_entry_no_xdev_guarded("a.txt", &|_| Ok(()))
        .unwrap();
    root.remove_entry("full/b.txt").unwrap();
    assert_eq!(mode(), DISGUISED);
}

fn attrib(change: &str, path: &Path) {
    let out = Command::new("attrib").arg(change).arg(path).output();
    let out = out.unwrap();
    assert!(out.status.success(), "{out:?}");
}

/// An entry that stands in for a placeholder which shows no tag (see
/// `checkpoint_format::seam::recalled_for_test`).
fn placeholder(path: &Path) -> PathBuf {
    std::env::set_var("CHECKPOINT_ALLOW_TEST_HOOKS", "1");
    std::env::set_var("CHECKPOINT_TEST_OFFLINE_IS_RECALLED", "1");
    attrib("+O", path);
    path.to_path_buf()
}

/// Nothing looked before: each primitive refuses by itself, whatever was
/// known of the entry, and the entry stays as it is.
#[test]
fn every_primitive_refuses_a_placeholder_it_meets() {
    let _alone = disguised();
    let (tmp, root) = tree("placeholders-met");
    let file = placeholder(&tmp.path().join("a.txt"));
    let folder = placeholder(&tmp.path().join("empty"));
    let full = placeholder(&tmp.path().join("full"));
    let refused = |what: &str, error: checkpoint_format::CheckpointError| {
        assert_eq!(error.code, "fs/reparse-point-refused", "{what}: {error:?}");
        assert!(
            error.message.contains("content is not on this disk"),
            "{what}: {}",
            error.message
        );
    };
    let name = ChildName::Checked;
    refused(
        "a file",
        root.remove_workspace_child(name("a.txt")).unwrap_err(),
    );
    let guarded = root.remove_workspace_child_guarded("a.txt", &|_| Ok(()));
    refused("a file it compared", guarded.unwrap_err());
    let removed = root.remove_empty_workspace_child_dir(name("empty"));
    refused("an empty folder", removed.unwrap_err());
    refused(
        "a folder",
        root.open_workspace_child(name("full")).err().unwrap(),
    );
    let top = WinRootedDir::open(&full).unwrap();
    refused("the top", top.check_workspace_root().unwrap_err());
    refused(
        "the top of contents",
        top.check_workspace_dir().unwrap_err(),
    );

    // The look that comes before finds all three.
    let survey = root.survey_for_removal(&|_| false, 2);
    assert_eq!(survey.refused.entries, 3, "{survey:?}");
    // A folder hides nothing from the holder walk without a word.
    match root.removal_blockers(options()) {
        RemovalCheck::CannotTell(why) => {
            let paths: Vec<&str> = why.sample.iter().map(|(p, _)| p.as_str()).collect();
            assert_eq!(paths, ["empty", "full"], "{why:?}");
        }
        other => panic!("{other:?}"),
    }

    assert_eq!(std::fs::read(&file).unwrap(), b"mine");
    assert!(folder.is_dir() && full.join("b.txt").is_file());
    for path in [&file, &folder, &full] {
        attrib("-O", path);
    }
    root.remove_workspace_child(name("a.txt")).unwrap();
    root.remove_empty_workspace_child_dir(name("empty"))
        .unwrap();
    drop(root.open_workspace_child(name("full")).unwrap());
}
