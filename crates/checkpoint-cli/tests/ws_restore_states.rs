//! Every state a stopped restore can be met in, against `--yes` and
//! `--abandon`: how far it had come, what became of its container, and whether
//! the repository is still there. Whatever is left alone, `--abandon` ends with
//! the record back at `reclaimed`, the rescue comes back elsewhere, nothing of
//! the owner's is changed, and what is kept is told with its place.
//! (docs/HAZARDS.md H193, W53)
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/ws_restore_parked.rs"]
mod parked;
#[path = "cli/ws_restore_support.rs"]
mod support;
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::path::{Path, PathBuf};

use parked::{said, Parked};
use support::{snapshot_skipping, Entry, REMOVES_A_FOLDER};
use ws_sandbox::{link_dir, unlink_dir, write};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Container {
    AsItWas,
    /// Everyone may write in it.
    #[cfg(windows)]
    Opened,
    /// Everyone may write in its tree.
    #[cfg(windows)]
    TreeOpened,
    Link,
    File,
    Gone,
}

#[cfg(windows)]
const CONTAINERS: &[Container] = &[
    Container::AsItWas,
    Container::Opened,
    Container::TreeOpened,
    Container::Link,
    Container::File,
    Container::Gone,
];
#[cfg(not(windows))]
const CONTAINERS: &[Container] = &[
    Container::AsItWas,
    Container::Link,
    Container::File,
    Container::Gone,
];

#[cfg(windows)]
fn open_to_all(folder: &Path) {
    let out = std::process::Command::new("icacls")
        .arg(folder)
        .args(["/grant", "*S-1-1-0:(F)"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

/// Everything in `folder`, also what `project_snapshot` leaves out.
fn all(folder: &Path) -> Vec<(String, Entry)> {
    snapshot_skipping(folder, &[], &[])
}

/// What somebody did to the container `at`. Returns the folder whose content
/// must be the same at the end, if any.
fn disturb(how: Container, at: &Path, aside: &Path) -> Option<PathBuf> {
    match how {
        Container::AsItWas => None,
        #[cfg(windows)]
        Container::Opened => {
            open_to_all(at);
            Some(at.to_path_buf())
        }
        #[cfg(windows)]
        Container::TreeOpened => {
            let tree = at.join("tree");
            if !tree.exists() {
                return None;
            }
            open_to_all(&tree);
            Some(at.to_path_buf())
        }
        Container::Link => {
            std::fs::rename(at, aside).unwrap();
            link_dir(aside, at);
            Some(aside.to_path_buf())
        }
        Container::File => {
            std::fs::rename(at, aside).unwrap();
            std::fs::write(at, "the owner's\n").unwrap();
            Some(aside.to_path_buf())
        }
        Container::Gone => {
            std::fs::remove_dir_all(at).unwrap();
            None
        }
    }
}

/// One row of the table. `repo`: the repository is where it was.
fn row(with_git: bool, seam: &str, how: Container, repo: bool, verb: &str) {
    let case = format!("git {with_git}, {seam}, {how:?}, repository there {repo}, {verb}");
    let gone = Parked::new("states", with_git);
    gone.killed(&[], seam);
    let placed = gone.tree.exists();
    let container = gone.container();
    if how != Container::AsItWas && !container.exists() {
        return; // It was removed by then.
    }
    let aside = gone.sb.0.join("aside");
    let theirs = disturb(how, &container, &aside);
    let before = theirs.as_deref().map(all);
    if !repo {
        let main = gone.repo.as_ref().unwrap();
        std::fs::rename(main, main.with_file_name("main-moved")).unwrap();
    }

    let mut out = gone.restore(&[verb]);
    let first = (out.code, support::refused_code(&out), gone.state());
    let removes = |text: &str| text.contains(REMOVES_A_FOLDER) || text.contains("Remove-Item");
    if theirs.is_some() {
        assert!(!removes(&said(&out)), "{case}: {}", said(&out));
    }
    if verb == "--yes" && gone.state() == "restoring" {
        // Refused: everything is as it was, and `--abandon` ends it.
        assert_ne!(out.code, 0, "{case}");
        out = gone.restore(&["--abandon"]);
    }
    let end = format!("{case}: {first:?}: {}", said(&out));
    if !with_git && placed && verb == "--abandon" {
        // The files are there: it is finished, not let go of.
        assert_eq!(first.1, "ws/restore-placed", "{end}");
        out = gone.restore(&["--yes"]);
        assert_eq!(out.code, 0, "{end}: {}", said(&out));
    }
    assert_eq!(out.code, 0, "{end}");
    if theirs.is_some() {
        assert!(!removes(&said(&out)), "{end}");
    }
    let after = theirs.as_deref().map(all);
    assert_eq!(after, before, "{end}");
    match how {
        Container::File => assert_eq!(std::fs::read(&container).unwrap(), b"the owner's\n"),
        Container::Link => assert!(std::fs::symlink_metadata(&container).unwrap().is_symlink()),
        _ => {}
    }
    if theirs.is_some() {
        assert!(
            said(&out).contains(container.to_str().unwrap()),
            "where it is: {end}"
        );
    }
    let state = gone.state();
    eprintln!(
        "ROW | {} | {} | {how:?} | {} | {} | {} | {} | {state} |",
        if with_git { "Git" } else { "plain" },
        seam,
        if placed { "placed" } else { "in it" },
        if repo { "there" } else { "gone" },
        verb,
        match first.0 {
            0 => "done".to_string(),
            _ => format!("`{}`", first.1),
        },
    );
    if state == "ready" {
        gone.is_back_at(&gone.tree, &end);
    } else {
        if gone.tree.exists() {
            gone.is_whole(&gone.tree, &end);
        }
        gone.comes_back_elsewhere(&end);
    }
    if how == Container::Link {
        unlink_dir(&container);
    }
}

fn rows(with_git: bool, seam: &str) {
    for how in CONTAINERS {
        for repo in [true, false] {
            // Without the repository only what differs then.
            if !repo && (!with_git || !matches!(how, Container::AsItWas | Container::Gone)) {
                continue;
            }
            for verb in ["--yes", "--abandon"] {
                row(with_git, seam, *how, repo, verb);
            }
        }
    }
}

#[test]
fn plain_staged() {
    rows(false, "staged-recorded-unplaced");
}

#[test]
fn plain_placed() {
    rows(false, "placed-record-unfinished");
}

#[test]
fn git_staged() {
    rows(true, "staged-recorded-unplaced");
}

#[test]
fn git_prepared() {
    rows(true, "registering-recorded");
}

#[test]
fn git_published() {
    rows(true, "published");
}

#[test]
fn git_placing() {
    rows(true, "placing-recorded");
}

#[test]
fn git_renamed() {
    rows(true, "renamed-unrecorded");
}

/// A stranger's folder at the container's name holds what an unfinished
/// placement looks like: nothing in it is taken for ckpt's.
#[test]
fn a_link_to_a_folder_that_looks_like_a_container() {
    let gone = Parked::new("states-lookalike", true);
    gone.killed(&[], "placing-recorded");
    let container = gone.container();
    let theirs = gone.sb.0.join("theirs");
    std::fs::remove_dir_all(&container).unwrap();
    write(&theirs, "tree/mine.txt", "the owner's\n");
    link_dir(&theirs, &container);
    let out = gone.restore(&["--yes"]);
    assert_ne!(out.code, 0, "{}", said(&out));
    let out = gone.restore(&["--abandon"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    assert_eq!(support::names(&theirs), ["tree"]);
    assert!(!gone.tree.exists(), "{}", said(&out));
    unlink_dir(&container);
    gone.comes_back_elsewhere("a lookalike");
}
