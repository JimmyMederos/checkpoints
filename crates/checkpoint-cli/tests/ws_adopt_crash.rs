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

const CASES: &[(&str, fn())] = &[
    ("ws-adopt:marked-unrecorded", marked_unrecorded),
    (
        "ws-adopt:marker-repaired-record-untouched",
        marker_repaired_record_untouched,
    ),
    ("ws-adopt:recorded-unexcluded", recorded_unexcluded),
];

/// The executed names equal `WS_ADOPT_CRASH_POINTS` exactly.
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
    assert_eq!(executed, checkpoint_store::seam::WS_ADOPT_CRASH_POINTS);
}
