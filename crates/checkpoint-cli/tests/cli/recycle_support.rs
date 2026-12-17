//! A project with a released workspace to recycle, a recycle killed at a seam,
//! and what must hold afterwards: `ws_recycle_crash.rs` and
//! `ws_recycle_states.rs`.

#![allow(dead_code)]

use std::fs;
use std::path::Path;
use std::time::Duration;

use super::recycle_os::{as_committed, executable};
use super::support::{snapshot, text, write, Entry, Out, World};

pub const LIMIT: Duration = Duration::from_secs(120);

pub fn ck(w: &World, args: &[&str]) -> Out {
    w.ckpt_within(&[], args, LIMIT)
}

pub fn rev(w: &World, name: &str) -> String {
    w.git(&w.proj(), &["rev-parse", name]).trim().to_string()
}

/// A project (ignore rules committed, a saved head), a workspace `agent-1`
/// at `c1` with a day's work in it, released, and `c2` to recycle into.
pub fn setup(tag: &str) -> (World, String, String) {
    let w = World::new(tag);
    let proj = w.proj();
    write(&proj, ".gitignore", "target/\n.env\n");
    write(&proj, ".ckptignore", "target/\n");
    let exclude = proj.join(".git/info/exclude");
    let kept: String = fs::read_to_string(&exclude)
        .unwrap()
        .lines()
        .filter(|l| *l != "/.ckptignore")
        .map(|l| format!("{l}\n"))
        .collect();
    fs::write(&exclude, kept).unwrap();
    as_committed(&w);
    for i in 0..20 {
        write(&proj, &format!("keep/k{i:02}.txt"), &format!("kept {i}\n"));
    }
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "c1"]);
    let c1 = rev(&w, "HEAD");
    write(&proj, "src/main.rs", "fn main() { println!(\"c2\"); }\n");
    fs::remove_file(proj.join("two.txt")).unwrap();
    fs::remove_dir_all(proj.join("src/deep")).unwrap();
    write(&proj, "src/deep", "now a file\n");
    executable(&w, "bin/run.sh", false);
    for i in 0..30 {
        write(
            &proj,
            &format!("gen/g{i:02}.txt"),
            &format!("generated {i}\n"),
        );
    }
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "c2"]);
    let c2 = rev(&w, "HEAD");
    assert_eq!(ck(&w, &["save", "-m", "project"]).code, 0);
    let out = ck(&w, &["ws", "new", "agent-1", "--rev", &c1, "--no-sync"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let ws = w.ws("agent-1");
    write(&ws, "target/debug/app", "built\n");
    write(&ws, ".env", "SECRET=1\n");
    write(&ws, "notes/HANDOFF.md", "handoff\n");
    write(&ws, "keep/k03.txt", "edited, not committed\n");
    assert_eq!(ck(&w, &["ws", "release", "agent-1"]).code, 0);
    (w, c1, c2)
}

pub fn state_of(w: &World, name: &str) -> String {
    w.records()
        .iter()
        .find(|r| text(r, &["name"]) == name)
        .map(|r| text(r, &["state"]).to_string())
        .unwrap_or_else(|| "absent".to_string())
}

pub fn old_id(w: &World) -> String {
    w.records()
        .iter()
        .find(|r| text(r, &["name"]) == "agent-1")
        .map(|r| text(r, &["workspace_id"]).to_string())
        .unwrap()
}

pub fn kill(w: &World, seam: &str, c2: &str) {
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
            c2,
        ],
    );
    assert_ne!(
        out.code, 0,
        "{seam}: did not crash: {}{}",
        out.stdout, out.stderr
    );
    assert!(
        out.stdout.contains(&format!("CRASH-POINT {seam}")),
        "{seam}: {}{}",
        out.stdout,
        out.stderr
    );
}

pub fn rebuildable(path: &str) -> bool {
    path == "target" || path.starts_with("target/")
}

pub fn assert_exact(w: &World, ws: &Path, commit: &str, seam: &str) {
    let ours: Vec<(String, Entry)> = snapshot(ws)
        .into_iter()
        .filter(|(p, _)| !rebuildable(p))
        .collect();
    assert_eq!(ours, w.git_checkout_snapshot(commit), "{seam}: the tree");
    assert_eq!(w.git(ws, &["status", "--porcelain"]), "", "{seam}: status");
    assert_eq!(w.git(ws, &["rev-parse", "HEAD"]).trim(), commit, "{seam}");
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
    assert_eq!(w.staged(ws), theirs, "{seam}: the index");
}

/// The previous agent's files come back whole from the rescue.
pub fn assert_rescued(w: &World, seam: &str) {
    let back = w.base.join("restored");
    let id = old_id(w);
    let out = ck(
        w,
        &[
            "ws",
            "restore",
            &id,
            "--to",
            back.to_str().unwrap(),
            "--yes",
        ],
    );
    assert_eq!(out.code, 0, "{seam}: {}{}", out.stdout, out.stderr);
    assert_eq!(
        fs::read_to_string(back.join(".env")).unwrap(),
        "SECRET=1\n",
        "{seam}"
    );
    assert_eq!(
        fs::read_to_string(back.join("notes/HANDOFF.md")).unwrap(),
        "handoff\n",
        "{seam}"
    );
    assert_eq!(
        fs::read_to_string(back.join("keep/k03.txt")).unwrap(),
        "edited, not committed\n",
        "{seam}"
    );
    assert_eq!(
        fs::read_to_string(back.join("two.txt")).unwrap(),
        "second commit\n",
        "{seam}"
    );
}
