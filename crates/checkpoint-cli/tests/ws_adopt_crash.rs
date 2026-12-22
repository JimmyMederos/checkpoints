//! `ckpt ws adopt` killed between its steps: every crash seam in
//! `checkpoint_format::seam::WS_ADOPT_CRASH_POINTS` is armed in a child
//! `ckpt`, and the next `ws adopt` of the same folder finishes it, with one
//! workspace in the registry and nothing but the marker added to the tree.
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::path::{Path, PathBuf};

use ws_sandbox::{get, git, json, text, Sandbox};

const MARKER: &str = ".checkpoint-workspace";

/// A clone beside the project, with work in it.
fn clone(sb: &Sandbox) -> PathBuf {
    let tree = sb.tree("alpha");
    git(&tree, &["init", "-q", "-b", "main"]);
    tree
}

fn marker(tree: &Path) -> Option<String> {
    std::fs::read_to_string(tree.join(MARKER)).ok()
}

fn records(sb: &Sandbox) -> usize {
    let out = sb.ckpt(&["ws", "list", "--all", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    get(&json(&out), &["workspaces"]).as_array().unwrap().len()
}

fn killed(sb: &Sandbox, seam: &str, tree: &Path) {
    let out = sb.ckpt_crash(seam, &["ws", "adopt", tree.to_str().unwrap(), "--json"]);
    let reached = out.stdout.contains(&format!("CRASH-POINT {seam}"));
    assert!(reached, "{seam}: {}{}", out.stdout, out.stderr);
}

/// `ws adopt` of `tree`, and what it says it did.
fn adopted(sb: &Sandbox, tree: &Path) -> String {
    let out = sb.ckpt(&["ws", "adopt", tree.to_str().unwrap(), "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    assert_eq!(get(&doc, &["git_excluded"]).as_bool(), Some(true));
    let found = marker(tree).expect("the marker");
    assert!(found.contains(text(&doc, &["workspace", "workspace_id"])));
    let status = git(tree, &["status", "--porcelain", "-uall"]);
    assert!(!status.contains(MARKER), "{status}");
    assert_eq!(records(sb), 1);
    text(&doc, &["action"]).to_string()
}

fn marked_unrecorded() {
    let sb = Sandbox::new("k-adopt-marked");
    let tree = clone(&sb);
    killed(&sb, "ws-adopt:marked-unrecorded", &tree);
    let orphan = marker(&tree).expect("the marker was written");
    assert_eq!(records(&sb), 0);
    // Nobody's: replaced, not taken for a workspace that is gone.
    assert_eq!(adopted(&sb, &tree), "registered");
    assert_ne!(marker(&tree).unwrap(), orphan);
}

fn marker_repaired_record_untouched() {
    let sb = Sandbox::new("k-adopt-repaired");
    let tree = clone(&sb);
    let id = sb.adopt(&tree);
    let first = marker(&tree).unwrap();
    let record = sb.record(&id);
    std::fs::remove_file(tree.join(MARKER)).unwrap();
    killed(&sb, "ws-adopt:marker-repaired-record-untouched", &tree);
    assert_eq!(marker(&tree).unwrap(), first);
    assert_eq!(sb.record(&id), record);
    assert_eq!(adopted(&sb, &tree), "already_registered");
}

fn recorded_unexcluded() {
    let sb = Sandbox::new("k-adopt-unexcluded");
    let tree = clone(&sb);
    killed(&sb, "ws-adopt:recorded-unexcluded", &tree);
    assert_eq!(records(&sb), 1);
    assert!(git(&tree, &["status", "--porcelain", "-uall"]).contains(MARKER));
    assert_eq!(adopted(&sb, &tree), "already_registered");
}

/// A linked worktree at `alpha`, of a repository beside it.
fn worktree(sb: &Sandbox) -> PathBuf {
    let repo = sb.0.join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
    let tree = sb.ws_dir().join("alpha");
    let args = ["worktree", "add", "-q", "--detach", tree.to_str().unwrap()];
    git(&repo, &args);
    tree
}

/// The id in Git's folder of the worktree, and it is the marker's.
fn agreed_id(tree: &Path) -> String {
    let dir = git(tree, &["rev-parse", "--absolute-git-dir"]);
    let id = std::fs::read_to_string(Path::new(dir.trim()).join("ckpt-id")).unwrap();
    let id = id.lines().next().unwrap().to_string();
    assert!(marker(tree).unwrap().contains(&id), "{id}");
    id
}

#[cfg(target_os = "linux")]
fn identified_unrecorded() {
    let sb = Sandbox::new("k-adopt-identified");
    let tree = worktree(&sb);
    killed(&sb, "ws-adopt:identified-unrecorded", &tree);
    assert_eq!(records(&sb), 0);
    let nobodys = agreed_id(&tree);
    assert_eq!(adopted(&sb, &tree), "registered");
    assert_ne!(agreed_id(&tree), nobodys);
}

/// The worktree of a workspace is gone and another one is in its place.
#[cfg(target_os = "linux")]
fn old_settled_new_unrecorded() {
    let sb = Sandbox::new("k-adopt-settled");
    let tree = worktree(&sb);
    let old = sb.adopt(&tree);
    let repo = sb.0.join("repo");
    git(&repo, &["worktree", "remove", tree.to_str().unwrap()]);
    git(
        &repo,
        &["worktree", "add", "-q", "--detach", tree.to_str().unwrap()],
    );
    killed(&sb, "ws-adopt:old-settled-new-unrecorded", &tree);
    assert_eq!(text(&sb.record(&old), &["state"]), "removed");
    assert_eq!(records(&sb), 1);
    let new = sb.adopt(&tree);
    assert_ne!(new, old);
    assert_eq!(agreed_id(&tree), new);
    assert_eq!(text(&sb.record(&old), &["state"]), "removed");
    assert_eq!(records(&sb), 2);
}

const CASES: &[(&str, fn())] = &[
    ("ws-adopt:marked-unrecorded", marked_unrecorded),
    (
        "ws-adopt:marker-repaired-record-untouched",
        marker_repaired_record_untouched,
    ),
    ("ws-adopt:recorded-unexcluded", recorded_unexcluded),
    #[cfg(target_os = "linux")]
    ("ws-adopt:identified-unrecorded", identified_unrecorded),
    #[cfg(target_os = "linux")]
    (
        "ws-adopt:old-settled-new-unrecorded",
        old_settled_new_unrecorded,
    ),
];

/// The executed names equal `WS_ADOPT_CRASH_POINTS` exactly. Windows does not
/// tell one linked worktree from another yet, and reaches the first three.
#[test]
fn every_adopt_seam_is_killed_and_recovered() {
    if !ws_sandbox::git_available() {
        return;
    }
    let mut executed = Vec::new();
    for (seam, case) in CASES {
        eprintln!("== {seam}");
        case();
        executed.push(*seam);
    }
    let points = checkpoint_store::seam::WS_ADOPT_CRASH_POINTS;
    assert_eq!(executed, points[..if cfg!(windows) { 3 } else { 5 }]);
}
