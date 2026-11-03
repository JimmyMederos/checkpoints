//! Real-process kill proofs for `ckpt ws new` (docs/HAZARDS.md H148).
//!
//! Every seam in `checkpoint_format::seam::WS_NEW_CRASH_POINTS` is armed in
//! a child `ckpt`, which aborts there. The parent checks what a cold reader
//! finds: the target is absent, or holds the whole tree with its marker; the
//! record says `creating`; a plain rerun refuses and names the way out. Then
//! `--continue` finishes it (the exact tree, git attached, `git status`
//! clean, the record ready), or, before the tree is placed, `--abandon`
//! leaves nothing behind (no record, no staging, no branch). The executed
//! set is asserted equal to the declared slice.
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_new_support.rs"]
mod support;

use support::{snapshot, text, write, World};

fn creating(w: &World) -> Vec<checkpoint_format::JsonValue> {
    w.records()
        .into_iter()
        .filter(|r| text(r, &["state"]) == "creating")
        .collect()
}

fn kill(w: &World, seam: &str, extra: &[&str]) {
    let mut args = vec!["ws", "new", "agent"];
    args.extend_from_slice(extra);
    let out = w.ckpt_crash(seam, &args);
    assert_ne!(
        out.code, 0,
        "{seam}: did not crash: {}{}",
        out.stdout, out.stderr
    );
    assert!(
        out.stdout.contains(&format!("CRASH-POINT {seam}")),
        "{seam}: {}",
        out.stdout
    );
}

fn finish_and_check(w: &World, seam: &str) {
    let ws = w.ws("agent");
    let commit = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
    // A plain rerun names the interrupted run and does nothing.
    let out = w.ckpt(&["ws", "new", "agent"]);
    assert_eq!(out.code, 1, "{seam}: {}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/new-interrupted", "{seam}");
    let out = w.ckpt(&["ws", "new", "agent", "--continue", "--json"]);
    assert_eq!(out.code, 0, "{seam}: {}{}", out.stdout, out.stderr);
    assert_eq!(
        text(&out.json(), &["workspace", "state"]),
        "ready",
        "{seam}"
    );
    assert_eq!(snapshot(&ws), w.git_checkout_snapshot(&commit), "{seam}");
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "", "{seam}");
    assert_eq!(w.git(&ws, &["rev-parse", "HEAD"]).trim(), commit, "{seam}");
    assert!(creating(w).is_empty(), "{seam}");
    // Nothing of the run is left beside the tree.
    assert_eq!(w.ws_root_names(), ["agent"], "{seam}");
}

/// (seam, placed when it fires)
const CASES: &[(&str, bool)] = &[
    ("ws-new:intent-recorded", false),
    ("ws-new:staged-unplaced", false),
    ("ws-new:placed-git-unattached", true),
    ("ws-new:attached-record-unfinished", true),
];

#[test]
fn every_ws_new_seam_is_killed_and_recovered() {
    let mut executed: Vec<&str> = Vec::new();
    for (seam, placed) in CASES {
        eprintln!("== {seam}");
        let w = World::new(&format!("crash-{}", seam.trim_start_matches("ws-new:")));
        kill(&w, seam, &[]);
        let ws = w.ws("agent");
        assert_eq!(creating(&w).len(), 1, "{seam}: the record says creating");
        assert_eq!(ws.exists(), *placed, "{seam}");
        if *placed {
            assert!(ws.join(".checkpoint-workspace").is_file(), "{seam}");
        }
        // The list shows it for what it is.
        let out = w.ckpt(&["ws", "list"]);
        assert!(out.stdout.contains("CREATING"), "{seam}: {}", out.stdout);
        // Reclaim refuses it.
        let out = w.ckpt(&["ws", "reclaim", "agent", "--yes"]);
        assert_eq!(out.code, 1, "{seam}");
        finish_and_check(&w, seam);
        executed.push(seam);
    }
    executed.sort_unstable();
    let mut declared: Vec<&str> = checkpoint_store::seam::WS_NEW_CRASH_POINTS.to_vec();
    declared.sort_unstable();
    assert_eq!(executed, declared);
}

#[test]
fn an_unplaced_run_is_abandoned_without_a_trace() {
    for seam in ["ws-new:intent-recorded", "ws-new:staged-unplaced"] {
        let w = World::new("abandon");
        kill(&w, seam, &[]);
        let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
        assert_eq!(out.code, 0, "{seam}: {}{}", out.stdout, out.stderr);
        assert!(w.records().is_empty(), "{seam}");
        assert!(
            w.ws_root_names().is_empty(),
            "{seam}: {:?}",
            w.ws_root_names()
        );
        let branches = w.git(&w.proj(), &["branch", "--list"]);
        assert!(!branches.contains("agent"), "{seam}: {branches}");
        // And the name is free again.
        let out = w.ckpt(&["ws", "new", "agent", "--no-sync"]);
        assert_eq!(out.code, 0, "{seam}: {}{}", out.stdout, out.stderr);
    }
}

/// A tree placed before git got to it is exactly the import: `--abandon`
/// takes it back out (after comparing it), leaving nothing. Once git has it,
/// or once it is no longer exactly what was written, it is kept.
#[test]
fn a_placed_run_is_abandoned_only_while_it_is_untouched_and_unattached() {
    let w = World::new("abandon-placed");
    kill(&w, "ws-new:placed-git-unattached", &[]);
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(w.records().is_empty());
    assert!(w.ws_root_names().is_empty(), "{:?}", w.ws_root_names());

    // Changed after it was placed: kept.
    let w = World::new("abandon-edited");
    kill(&w, "ws-new:placed-git-unattached", &[]);
    write(&w.ws("agent"), "README.md", "someone's edit\n");
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/new-abandon-placed");
    assert_eq!(
        std::fs::read_to_string(w.ws("agent").join("README.md")).unwrap(),
        "someone's edit\n"
    );
    assert_eq!(w.ws_root_names(), ["agent"], "nothing aside is left");

    // Registered with git: kept, finished by --continue.
    let w = World::new("abandon-attached");
    kill(&w, "ws-new:attached-record-unfinished", &[]);
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/new-abandon-placed");
    finish_and_check(&w, "after a refused abandon");
}

/// git refuses the branch after the tree was placed (made meanwhile at
/// another commit): the run takes its own tree back out and leaves nothing,
/// instead of a `creating` workspace nothing can finish (review finding 5).
#[test]
fn a_branch_taken_after_the_tree_was_placed_leaves_nothing() {
    let w = World::new("branch-race");
    kill(&w, "ws-new:placed-git-unattached", &[]);
    w.git(&w.proj(), &["branch", "agent", "HEAD~1"]);
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/new-git-failed");
    assert!(out.stderr.contains("already exists") || out.stdout.contains("already exists"));
    assert!(!out.stdout.contains("Preparing worktree") && !out.stderr.contains("Preparing"));
    assert!(w.records().is_empty());
    assert!(w.ws_root_names().is_empty(), "{:?}", w.ws_root_names());
    // The branch it did not make is untouched.
    let one = w.git(&w.proj(), &["rev-parse", "HEAD~1"]);
    assert_eq!(w.git(&w.proj(), &["rev-parse", "agent"]), one);
}

/// A second `--continue` or `--abandon` while one runs is refused, not
/// interleaved (review finding 8).
#[test]
fn a_resume_while_another_runs_is_busy() {
    let w = World::new("resume-busy");
    kill(&w, "ws-new:staged-unplaced", &[]);
    let id = text(&creating(&w)[0], &["workspace_id"]).to_string();
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(w.store().join("workspaces").join(format!(".new-{id}.lock")))
        .unwrap();
    lock.try_lock().unwrap();
    for flag in ["--continue", "--abandon"] {
        let out = w.ckpt(&["ws", "new", "agent", flag]);
        assert_eq!(out.code, 1, "{flag}: {}{}", out.stdout, out.stderr);
        assert_eq!(out.code_word(), "ws/new-busy", "{flag}");
    }
    assert_eq!(creating(&w).len(), 1);
    drop(lock);
    finish_and_check(&w, "after the lock was let go");
}

/// The slow path (a conversion applies) has the same windows.
#[test]
fn the_git_path_recovers_too() {
    for seam in [
        "ws-new:intent-recorded",
        "ws-new:attached-record-unfinished",
    ] {
        let w = World::new("slowcrash");
        write(&w.proj(), ".gitattributes", "*.txt eol=crlf\n");
        write(&w.proj(), "lines.txt", "a\nb\n");
        w.git(&w.proj(), &["add", "-A"]);
        w.git(&w.proj(), &["commit", "-q", "-m", "crlf"]);
        kill(&w, seam, &[]);
        assert_eq!(creating(&w).len(), 1, "{seam}");
        finish_and_check(&w, seam);
    }
}
