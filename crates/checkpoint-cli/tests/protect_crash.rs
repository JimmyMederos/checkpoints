//! `ckpt protect` killed: every crash seam in
//! `checkpoint_format::seam::PROTECT_CRASH_POINTS`, and those of the
//! registration and the save that it goes through, are armed in a child `ckpt`,
//! and the next run finishes with one record for each worktree, all saved.
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::path::PathBuf;

use ws_sandbox::{get, git, json, text, Sandbox};

/// The project of [`Sandbox::new`] as a repository with two linked worktrees.
fn world(tag: &str) -> (Sandbox, [PathBuf; 2]) {
    let sb = Sandbox::new(tag);
    let project = sb.project();
    git(&project, &["init", "-q", "-b", "main"]);
    std::fs::write(project.join(".gitignore"), ".env\n").unwrap();
    git(&project, &["add", ".gitignore"]);
    git(&project, &["commit", "-q", "-m", "one"]);
    let trees = ["one", "two"].map(|name| {
        let tree = sb.ws_dir().join(name);
        let args = ["worktree", "add", "-q", "--detach", tree.to_str().unwrap()];
        git(&project, &args);
        std::fs::write(tree.join(".env"), name).unwrap();
        tree
    });
    (sb, trees)
}

fn killed(sb: &Sandbox, seam: &str) {
    let out = sb.ckpt_crash(seam, &["protect", "--run", "--json"]);
    let reached = out.stdout.contains(&format!("CRASH-POINT {seam}"));
    assert!(reached, "{seam}: {}{}", out.stdout, out.stderr);
    // The head of a workspace is never there without its mark.
    for file in std::fs::read_dir(sb.store().join("heads")).unwrap() {
        let file = file.unwrap();
        let name = file.file_name().into_string().unwrap();
        if name.starts_with("ws-") {
            let head = std::fs::read(file.path()).unwrap();
            let head = checkpoint_format::parse_json_bytes(&head).unwrap();
            assert_eq!(
                format!("{}.json", text(&head, &["workspace"])),
                name,
                "{seam}"
            );
        }
    }
}

/// The next run ends well, and each worktree is one workspace with its `.env`.
fn finishes(sb: &Sandbox, trees: &[PathBuf], records: usize) {
    // `status` relies on no look so soon after a change.
    std::thread::sleep(std::time::Duration::from_millis(30));
    let out = sb.ckpt(&["protect", "--run", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    let rows = get(&doc, &["worktrees"]).as_array().unwrap();
    assert_eq!(rows.len(), trees.len());
    for (n, row) in rows.iter().enumerate() {
        let id = text(row, &["workspace_id"]);
        let into = sb.0.join(format!("back-{n}"));
        let out = sb.ckpt(&["materialize", id, into.to_str().unwrap()]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        let name = PathBuf::from(text(row, &["path"]));
        let env = std::fs::read_to_string(into.join(".env")).unwrap();
        assert_eq!(Some(env.as_str()), name.file_name().unwrap().to_str());
        // Nothing was left that Git sees.
        assert_eq!(git(&name, &["status", "--porcelain", "-uall"]), "");
    }
    let listed = json(&sb.ckpt(&["ws", "list", "--json"]));
    assert_eq!(
        get(&listed, &["workspaces"]).as_array().unwrap().len(),
        records
    );
    let out = sb.ckpt(&["protect", "status"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

#[test]
fn every_protect_seam_is_killed_and_the_next_run_finishes() {
    for seam in checkpoint_store::seam::PROTECT_CRASH_POINTS {
        let (sb, trees) = world("k-protect");
        killed(&sb, seam);
        // What was not written says nothing.
        assert_eq!(sb.ckpt(&["protect", "status"]).code, 1);
        finishes(&sb, &trees, 2);
    }
}

#[test]
fn a_kill_while_one_is_registered_or_saved_leaves_no_second_record() {
    for seam in [
        "ws-adopt:identified-unrecorded",
        "ws-adopt:recorded-unexcluded",
        "save:manifests-written-record-unwritten",
        "save:record-written-head-unmoved",
        "save:head-moved-journal-unwritten",
    ] {
        let (sb, trees) = world("k-protect-in");
        killed(&sb, seam);
        finishes(&sb, &trees, 2);
    }
}

/// Killed once it marked a worktree `removed`: that stays so, and is shown.
#[test]
fn a_kill_after_a_worktree_was_seen_to_be_gone_loses_nothing() {
    let (sb, trees) = world("k-protect-gone");
    finishes(&sb, &trees, 2);
    let one = trees[0].to_str().unwrap();
    git(&sb.project(), &["worktree", "remove", one]);
    killed(&sb, "protect:done-status-unwritten");
    let out = sb.ckpt(&["protect", "status"]);
    assert!(out.stdout.contains("ckpt materialize"), "{}", out.stdout);
    let out = sb.ckpt(&["protect", "--run"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}
