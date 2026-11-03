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

use std::os::unix::fs::PermissionsExt;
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

/// A tree placed before git got to it is never deleted (H148): `--abandon`
/// lets go of it (unregistered, ckpt's marker removed) and keeps every file,
/// the owner's included, and says so. One git has registered is kept
/// registered, for `--continue`.
#[test]
fn abandon_after_placement_keeps_every_file() {
    let w = World::new("abandon-placed");
    let commit = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
    kill(&w, "ws-new:placed-git-unattached", &[]);
    let ws = w.ws("agent");
    write(&ws, "NOTES.md", "the owner's work\n");
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("is not a git worktree"),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains("Remove it yourself"), "{}", out.stdout);
    assert!(w.records().is_empty(), "unregistered");
    assert_eq!(
        std::fs::read_to_string(ws.join("NOTES.md")).unwrap(),
        "the owner's work\n"
    );
    assert!(
        !ws.join(".checkpoint-workspace").exists(),
        "ckpt's marker is gone"
    );
    let mut expected = w.git_checkout_snapshot(&commit);
    expected.push((
        "NOTES.md".to_string(),
        support::Entry::File(
            std::fs::metadata(ws.join("NOTES.md"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            b"the owner's work\n".to_vec(),
        ),
    ));
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(snapshot(&ws), expected, "every file is still there");
    assert_eq!(w.ws_root_names(), ["agent"], "nothing aside");
    // The name is free again (the branch was never made).
    let out = w.ckpt(&["ws", "new", "agent2", "--branch", "agent", "--no-sync"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);

    // Registered with git: kept, finished by --continue.
    let w = World::new("abandon-attached");
    kill(&w, "ws-new:attached-record-unfinished", &[]);
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/new-abandon-placed");
    finish_and_check(&w, "after a refused abandon");
}

/// git refuses the branch after the tree was placed (made meanwhile at
/// another commit): the run lets go of the tree, keeps every file (the
/// owner's added since included), reports what is there with git's own
/// words, and leaves the branch it did not make alone.
#[test]
fn a_branch_taken_after_the_tree_was_placed_keeps_the_files() {
    let w = World::new("branch-race");
    kill(&w, "ws-new:placed-git-unattached", &[]);
    w.git(&w.proj(), &["branch", "agent", "HEAD~1"]);
    let ws = w.ws("agent");
    write(&ws, "notes.txt", "agent work\n");
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/new-git-failed");
    let said = format!("{}{}", out.stdout, out.stderr);
    assert!(said.contains("is not a git worktree"), "{said}");
    assert!(said.contains("already exists"), "{said}");
    assert!(!said.contains("Preparing worktree"), "{said}");
    assert!(w.records().is_empty());
    assert_eq!(
        std::fs::read_to_string(ws.join("notes.txt")).unwrap(),
        "agent work\n"
    );
    assert!(ws.join("README.md").is_file(), "the commit's files stay");
    assert!(!ws.join(".git").exists());
    let one = w.git(&w.proj(), &["rev-parse", "HEAD~1"]);
    assert_eq!(w.git(&w.proj(), &["rev-parse", "agent"]), one);
}

/// The staging directory is removed only before placement: a record in any
/// other phase refuses, and the container stays.
#[test]
fn staging_is_removed_only_before_placement() {
    let w = World::new("staging-phase");
    kill(&w, "ws-new:staged-unplaced", &[]);
    let record = creating(&w).remove(0);
    let id = text(&record, &["workspace_id"]).to_string();
    let file = w.store().join("workspaces").join(format!("{id}.json"));
    let edited = std::fs::read_to_string(&file)
        .unwrap()
        .replace("\"phase\":\"intent\"", "\"phase\":\"placed-elsewhere\"");
    assert!(edited.contains("placed-elsewhere"), "{edited}");
    std::fs::write(&file, edited).unwrap();
    let before = w.ws_root_names();
    assert_eq!(before.len(), 1, "{before:?}");
    for flag in ["--abandon", "--continue"] {
        let out = w.ckpt(&["ws", "new", "agent", flag]);
        assert_eq!(out.code, 1, "{flag}: {}{}", out.stdout, out.stderr);
        assert_eq!(out.code_word(), "ws/new-staging-refused", "{flag}");
        assert_eq!(w.ws_root_names(), before, "{flag}: the container stays");
    }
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

/// Review 2, finding 5: git registered the worktree (its `.git` is in the
/// scratch) but did not answer in time: the record is kept, so the branch and registration are not stranded; with
/// git answering again, `--continue` finishes.
#[test]
fn a_registration_left_in_the_scratch_keeps_the_record() {
    let w = World::new("slow-git");
    let bin = w.base.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let real = String::from_utf8(
        std::process::Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let wrapper = bin.join("git");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ncase \" $* \" in *\" worktree add \"*) {real} \"$@\"; s=$?; sleep 4; exit $s ;; \
             *) exec {real} \"$@\" ;; esac\n",
            real = real.trim()
        ),
    )
    .unwrap();
    std::fs::set_permissions(
        &wrapper,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let out = w.ckpt_env(
        &[("PATH", path), ("CKPT_GIT_TIMEOUT_SECS", "1".to_string())],
        &["ws", "new", "agent", "--no-sync"],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        !out.stdout.contains("nothing of this run is left")
            && !out.stderr.contains("nothing of this run is left"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_eq!(creating(&w).len(), 1, "the record names what is left");
    assert!(w.ws("agent").join(".checkpoint-workspace").is_file());
    finish_and_check(&w, "after git answered again");
}
