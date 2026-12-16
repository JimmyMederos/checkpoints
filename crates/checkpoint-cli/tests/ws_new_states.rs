//! Every state a stopped `ws new` can be met in on Windows, against
//! `--continue` and `--abandon`: how far it had come, what became of its
//! private folder, and whether the repository is still there. Whatever is left
//! alone, one of the two ends it; a tree that is ready is git's own checkout;
//! nothing of the owner's is changed, and what is kept is told with its place,
//! never with a command that removes it. (docs/HAZARDS.md W55, H155)
#![cfg(windows)]
#![allow(dead_code)]

#[path = "cli/ws_new_support.rs"]
mod support;
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::path::{Path, PathBuf};

use support::{snapshot, text, Out, World};
use ws_sandbox::{link_dir, unlink_dir};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Container {
    AsItWas,
    /// Everyone may write in it.
    Opened,
    /// Everyone may write in its tree.
    TreeOpened,
    Link,
    File,
    Gone,
}

const CONTAINERS: &[Container] = &[
    Container::AsItWas,
    Container::Opened,
    Container::TreeOpened,
    Container::Link,
    Container::File,
    Container::Gone,
];

fn open_to_all(folder: &Path) {
    let out = std::process::Command::new("icacls")
        .arg(folder)
        .args(["/grant", "*S-1-1-0:(F)"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

/// What somebody did to the container `at`. Returns the folder whose content
/// must be the same at the end, if any.
fn disturb(how: Container, at: &Path, aside: &Path) -> Option<PathBuf> {
    match how {
        Container::AsItWas => None,
        Container::Opened => {
            open_to_all(at);
            Some(at.to_path_buf())
        }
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

fn said(out: &Out) -> String {
    format!("{}{}", out.stdout, out.stderr)
}

fn record(w: &World) -> Option<checkpoint_format::JsonValue> {
    let all = w.records();
    assert!(all.len() < 2, "{all:?}");
    all.into_iter().next()
}

/// One row of the table. `repo`: the repository is where it was.
fn row(seam: &str, how: Container, repo: bool, verb: &str) {
    let case = format!("{seam}, {how:?}, repository there {repo}, {verb}");
    let w = World::new("states");
    let commit = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
    let out = w.ckpt_crash(&format!("ws-new:{seam}"), &["ws", "new", "agent"]);
    assert!(out.stdout.contains("CRASH-POINT"), "{case}: {}", said(&out));
    let stopped = record(&w).expect("a record");
    let target = PathBuf::from(text(&stopped, &["path"]));
    let container = PathBuf::from(text(&stopped, &["create", "staging"]));
    let placed = target.exists();
    if how != Container::AsItWas && !container.exists() {
        return; // Not made yet, or removed by then.
    }
    let aside = w.base.join("aside");
    let theirs = disturb(how, &container, &aside);
    if how == Container::TreeOpened && theirs.is_none() {
        return; // Its tree is in its place.
    }
    let before = theirs.as_deref().map(snapshot);
    let dotgit = w.proj().join(".git");
    let moved = w.proj().join("git-moved");
    if !repo {
        std::fs::rename(&dotgit, &moved).unwrap();
    }

    let run = |flag: &str| w.ckpt(&["ws", "new", "agent", flag]);
    let mut out = run(verb);
    let first = (out.code, out.code_word());
    let removes = |text: &str| text.contains("Remove-Item") || text.contains("::Delete(");
    let mut all = said(&out);
    let state = |w: &World| record(w).map(|r| text(&r, &["state"]).to_string());
    if verb == "--continue" && state(&w).as_deref() == Some("creating") {
        // Refused: everything is as it was, and `--abandon`, which it names,
        // ends it.
        assert_ne!(out.code, 0, "{case}");
        assert!(all.contains("--abandon"), "{case}: {all}");
        assert_eq!(theirs.as_deref().map(snapshot), before, "{case}: {all}");
        out = run("--abandon");
        all.push_str(&said(&out));
    }
    let end = format!("{case}: {first:?}: {all}");
    let private = [
        "intent-recorded",
        "staged-private",
        "branching-recorded",
        "branch-made",
        "registering-recorded",
        "published",
    ];
    if verb == "--continue" && theirs.is_some() && private.contains(&seam) {
        // For what it is, not for a question that it made Git fail at.
        assert_eq!(first.1, "ws/new-staging-changed", "{end}");
    }
    assert_eq!(out.code, 0, "{end}");
    let state = state(&w);
    eprintln!(
        "ROW | {seam} | {} | {how:?} | {} | {verb} | {} | {} | {} |",
        if placed { "placed" } else { "in it" },
        if repo { "there" } else { "gone" },
        match first.0 {
            0 => "done".to_string(),
            _ => format!("`{}`", first.1),
        },
        state.as_deref().unwrap_or("no record"),
        if target.exists() {
            "at the target"
        } else {
            "none"
        },
    );

    assert!(
        matches!(state.as_deref(), None | Some("ready")),
        "{state:?}: {end}"
    );
    assert_eq!(theirs.as_deref().map(snapshot), before, "{end}");
    match how {
        Container::File => assert_eq!(std::fs::read(&container).unwrap(), b"the owner's\n"),
        Container::Link => assert!(std::fs::symlink_metadata(&container).unwrap().is_symlink()),
        _ => {}
    }
    if theirs.is_some() {
        assert!(!removes(&all), "{end}");
        assert!(
            all.contains(container.to_str().unwrap()),
            "where it is: {end}"
        );
    } else {
        // Without the repository nothing says what of it is the commit's, so it
        // is kept and told.
        let told = !repo && !placed && container.join("tree").exists();
        assert_eq!(container.exists(), told, "what is left: {end}");
        assert!(!told || all.contains(container.to_str().unwrap()), "{end}");
        assert!(!told || !removes(&all), "{end}");
    }
    if !repo {
        assert_eq!(state, None, "{end}");
        std::fs::rename(&moved, &dotgit).unwrap();
    }
    if target.exists() {
        // Whole, under the workspace's name, or not there at all.
        assert_eq!(snapshot(&target), w.git_checkout_snapshot(&commit), "{end}");
        let marker = target.join(".checkpoint-workspace").exists();
        assert_eq!(marker, state.is_some(), "{end}");
        if repo {
            assert_eq!(w.git(&target, &["status", "--porcelain"]), "", "{end}");
        }
    } else {
        assert_eq!(state, None, "{end}");
        assert!(!placed, "{end}");
    }
    if repo {
        let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
        assert!(!list.contains("locked"), "{end}: {list}");
        let private = w.proj().join(".git/ckpt-staging");
        assert_eq!(support::names(&private), Vec::<String>::new(), "{end}");
        // The branch stays once it was made, with the way to remove it while no
        // worktree has it.
        let made = !["intent-recorded", "staged-private", "branching-recorded"].contains(&seam);
        let branch = w.git(&w.proj(), &["branch", "--list", "agent"]);
        assert_eq!(!branch.is_empty(), made || state.is_some(), "{end}: {list}");
        let free = made && !list.contains("refs/heads/agent");
        assert_eq!(all.contains("branch -d "), free, "{end}: {list}");
    }
    if state.is_none() {
        // The name is free again, for a workspace somewhere else.
        let path = w.base.join("again");
        let mut args = vec!["ws", "new", "agent", "--path", path.to_str().unwrap()];
        let held = w.git(&w.proj(), &["branch", "--list", "agent"]);
        if !held.is_empty() {
            args.push("--detach");
        }
        let out = w.ckpt(&args);
        assert_eq!(out.code, 0, "{end}: {}", said(&out));
        assert!(!removes(&said(&out)), "{end}: {}", said(&out));
    }
    if how == Container::Link {
        unlink_dir(&container);
    }
}

fn rows(seam: &str) {
    for how in CONTAINERS {
        for repo in [true, false] {
            // Without the repository only what differs then.
            if !repo && !matches!(how, Container::AsItWas | Container::Gone) {
                continue;
            }
            for verb in ["--continue", "--abandon"] {
                row(seam, *how, repo, verb);
            }
        }
    }
}

#[test]
fn intent_recorded() {
    rows("intent-recorded");
}
#[test]
fn staged_private() {
    rows("staged-private");
}
#[test]
fn branching_recorded() {
    rows("branching-recorded");
}
#[test]
fn branch_made() {
    rows("branch-made");
}
#[test]
fn registering_recorded() {
    rows("registering-recorded");
}
#[test]
fn published() {
    rows("published");
}
#[test]
fn sentinel_written() {
    rows("sentinel-written");
}
#[test]
fn placing_recorded() {
    rows("placing-recorded");
}
#[test]
fn renamed_unrecorded() {
    rows("renamed-unrecorded");
}
#[test]
fn placed_recorded() {
    rows("placed-recorded");
}
#[test]
fn staging_cleared() {
    rows("staging-cleared");
}
