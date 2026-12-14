//! `ckpt ws new` in a project that borrows its objects through
//! `objects/info/alternates` (`git clone --shared`, `--reference`): the
//! fast path, cold and warm; a recycle killed part way and continued; and
//! the entries the reader does not follow, which take the git path.
//!
//! The recycle needs passwordless sudo for `--sudo-scan` (see
//! `ws_recycle.rs`). Linux only, like the workspace verbs.
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_new_support.rs"]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use support::{get, snapshot, text, write, Entry, World};

/// Move every object of the project into a bare clone beside it, which the
/// project then borrows from: none of the project's objects is its own.
fn borrow_objects(w: &World) -> PathBuf {
    let proj = w.proj();
    let upstream = w.base.join("upstream.git");
    w.git(
        &w.base,
        &[
            "clone",
            "-q",
            "--bare",
            proj.to_str().unwrap(),
            upstream.to_str().unwrap(),
        ],
    );
    let objects = proj.join(".git/objects");
    fs::write(
        objects.join("info/alternates"),
        format!("{}\n", upstream.join("objects").display()),
    )
    .unwrap();
    for entry in fs::read_dir(&objects).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
            fs::remove_dir_all(entry.path()).unwrap();
        }
    }
    for entry in fs::read_dir(objects.join("pack")).unwrap() {
        fs::remove_file(entry.unwrap().path()).unwrap();
    }
    assert!(w
        .git(&proj, &["count-objects", "-v"])
        .lines()
        .any(|l| l == "count: 0"));
    w.git(&proj, &["fsck", "--connectivity-only", "--no-dangling"]);
    upstream
}

fn rev(w: &World, name: &str) -> String {
    w.git(&w.proj(), &["rev-parse", name]).trim().to_string()
}

/// The tree at `ws` is git's checkout of `commit` (outside build output),
/// git sees it clean at `commit`, and its index is git's.
fn assert_exact(w: &World, ws: &Path, commit: &str) {
    let ours: Vec<(String, Entry)> = snapshot(ws)
        .into_iter()
        .filter(|(p, _)| p != "target" && !p.starts_with("target/"))
        .collect();
    assert_eq!(ours, w.git_checkout_snapshot(commit), "the tree");
    assert_eq!(w.git(ws, &["status", "--porcelain"]), "", "status");
    assert_eq!(w.git(ws, &["rev-parse", "HEAD"]).trim(), commit);
    let dir = w.base.join("reference-index");
    w.git(
        &w.proj(),
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            dir.to_str().unwrap(),
            commit,
        ],
    );
    let theirs = w.staged(&dir);
    w.git(
        &w.proj(),
        &["worktree", "remove", "--force", dir.to_str().unwrap()],
    );
    assert_eq!(w.staged(ws), theirs, "the index");
}

#[test]
fn a_project_that_borrows_its_objects_keeps_the_fast_path() {
    let w = World::new("alt-fast");
    borrow_objects(&w);
    let head = rev(&w, "HEAD");
    let cold = w.new_ws(&["a", "--no-sync"]);
    assert_eq!(text(&cold, &["method"]), "fast", "{cold:?}");
    assert_eq!(
        get(&cold, &["imported"]),
        &checkpoint_format::JsonValue::Bool(true)
    );
    assert_exact(&w, &w.ws("a"), &head);
    let warm = w.new_ws(&["b", "--no-sync"]);
    assert_eq!(text(&warm, &["method"]), "fast", "{warm:?}");
    assert_eq!(
        get(&warm, &["imported"]),
        &checkpoint_format::JsonValue::Bool(false)
    );
    assert_exact(&w, &w.ws("b"), &head);
    // A commit of the project's own on top of the borrowed ones.
    write(&w.proj(), "three.txt", "third\n");
    w.git(&w.proj(), &["add", "-A"]);
    w.git(&w.proj(), &["commit", "-q", "-m", "three"]);
    let three = rev(&w, "HEAD");
    let mixed = w.new_ws(&["c", "--no-sync"]);
    assert_eq!(text(&mixed, &["method"]), "fast", "{mixed:?}");
    assert_exact(&w, &w.ws("c"), &three);
}

#[test]
fn alternates_the_reader_does_not_follow_take_the_git_path() {
    let w = World::new("alt-git");
    let upstream = borrow_objects(&w);
    let head = rev(&w, "HEAD");
    let alternates = w.proj().join(".git/objects/info/alternates");
    // Git reads both: a path relative to the objects directory, and a
    // C-quoted one.
    let relative = "../../../upstream.git/objects\n".to_string();
    let quoted = format!("\"{}\"\n", upstream.join("objects").display());
    for (i, entry) in [relative, quoted].iter().enumerate() {
        fs::write(&alternates, entry).unwrap();
        assert_eq!(rev(&w, "HEAD"), head, "git reads {entry:?}");
        let name = format!("w{i}");
        let doc = w.new_ws(&[&name, "--no-sync"]);
        assert_eq!(text(&doc, &["method"]), "git", "{entry:?}: {doc:?}");
        assert!(
            text(&doc, &["fallback_reason"]).contains("alternates"),
            "{doc:?}"
        );
        assert_exact(&w, &w.ws(&name), &head);
    }
}

// ------------------------------------------------------- recycle, killed

const LIMIT: Duration = Duration::from_secs(120);

fn sudo_ok(test: &str) -> bool {
    let ok = std::process::Command::new("sudo")
        .args(["-n", "true"])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("SKIPPED {test}: needs passwordless sudo for --sudo-scan");
    }
    ok
}

/// A recycle killed after the tree is placed reads the commit again to
/// finish: `--continue` reads it through the alternates as the plan did.
#[test]
fn a_recycle_killed_in_a_borrowing_project_is_continued() {
    if !sudo_ok("a_recycle_killed_in_a_borrowing_project_is_continued") {
        return;
    }
    let w = World::new("alt-recycle");
    let proj = w.proj();
    write(&proj, ".gitignore", "target/\n");
    write(&proj, ".ckptignore", "target/\n");
    let exclude = proj.join(".git/info/exclude");
    let kept: String = fs::read_to_string(&exclude)
        .unwrap()
        .lines()
        .filter(|l| *l != "/.ckptignore")
        .map(|l| format!("{l}\n"))
        .collect();
    fs::write(&exclude, kept).unwrap();
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "c1"]);
    let c1 = rev(&w, "HEAD");
    write(&proj, "src/main.rs", "fn main() { println!(\"c2\"); }\n");
    write(&proj, "gen/g.txt", "generated\n");
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "c2"]);
    let c2 = rev(&w, "HEAD");
    borrow_objects(&w);
    let ck = |args: &[&str]| w.ckpt_within(&[], args, LIMIT);
    assert_eq!(ck(&["save", "-m", "project"]).code, 0);
    let out = ck(&["ws", "new", "agent-1", "--rev", &c1, "--no-sync"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let ws = w.ws("agent-1");
    write(&ws, "target/debug/app", "built\n");
    assert_eq!(ck(&["ws", "release", "agent-1"]).code, 0);
    let seam = "ws-recycle:placed-git-unswitched";
    let out = w.ckpt_crash(
        seam,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            &c2,
        ],
    );
    assert!(
        out.stdout.contains(&format!("CRASH-POINT {seam}")),
        "{}{}",
        out.stdout,
        out.stderr
    );
    let out = ck(&["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_exact(&w, &ws, &c2);
    assert_eq!(
        fs::read_to_string(ws.join("target/debug/app")).unwrap(),
        "built\n"
    );
}
