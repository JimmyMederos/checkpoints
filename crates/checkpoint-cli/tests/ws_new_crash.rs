//! Real-process kill proofs for `ckpt ws new` (docs/HAZARDS.md H148).
//!
//! Every seam in `checkpoint_format::seam::WS_NEW_CRASH_POINTS` is armed in
//! a child `ckpt`, which is killed there. The parent checks what a cold reader
//! finds: the target is absent, or holds the whole tree with its marker; the
//! record says `creating`; a plain rerun refuses and names the way out. Then
//! `--continue` finishes it (the exact tree, git attached, `git status`
//! clean, the record ready), or, before the tree is placed, `--abandon`
//! leaves nothing behind (no record, no staging, no branch). The executed
//! set is asserted equal to the declared slice.
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/ws_new_support.rs"]
mod support;

#[path = "ws_new_crash/review_r6.rs"]
mod review_r6;
#[path = "ws_new_crash/review_r7.rs"]
mod review_r7;
#[path = "ws_new_crash/review_r8.rs"]
mod review_r8;
#[path = "ws_new_crash/review_r9.rs"]
mod review_r9;

#[cfg(unix)]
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
    // The slow path's lock on the worktree is let go of.
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    assert!(!list.contains("locked"), "{seam}: {list}");
    // Nothing of the run is left beside the tree.
    assert_eq!(w.ws_root_names(), ["slot-01"], "{seam}");
}

/// A ready workspace still carrying this run's `ckpt <nonce>` lock (the
/// run stopped between the ready record and the unlock) is never stuck: a
/// read (`ws list`, a reclaim dry run) only says so and changes nothing
/// (review round 9), reclaim does not take the lock for the owner's, and
/// the next verb that writes (`ws release`) removes it.
fn ready_but_locked_is_cleared(w: &World) {
    let ws = w.ws("agent");
    let locked = |w: &World| {
        w.git(&w.proj(), &["worktree", "list", "--porcelain"])
            .lines()
            .any(|l| l.starts_with("locked ckpt "))
    };
    assert!(locked(w), "still locked by the run");
    assert!(creating(w).is_empty(), "the record is ready");
    let out = w.ckpt(&["ws", "list"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("ckpt's own lock is still on"),
        "{}",
        out.stdout
    );
    assert!(locked(w), "a read changes nothing");
    let out = w.ckpt(&["ws", "reclaim", "agent", "--dry-run", "--json"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert!(!said.contains("ws/worktree-locked"), "{said}");
    assert!(locked(w), "a dry run changes nothing");
    let out = w.ckpt(&["ws", "release", "agent"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!locked(w), "the verb that writes removed it");
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
}

/// `--abandon` of a run whose tree is provably its own lets go of it
/// (H158, H161: it is the way out whatever state the run stopped in):
/// nothing is deleted, no ckpt lock is left, the record goes, the branch
/// stays.
fn abandon_lets_go(w: &World, seam: &str) {
    let ws = w.ws("agent");
    let before = ws.exists().then(|| snapshot(&ws));
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    assert_eq!(out.code, 0, "{seam}: {}{}", out.stdout, out.stderr);
    assert!(creating(w).is_empty(), "{seam}: the record goes");
    if let Some(before) = before {
        assert_eq!(snapshot(&ws), before, "{seam}: every file kept");
    }
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    assert!(!list.contains("locked ckpt "), "{seam}: {list}");
}

/// (seam, the tree is there when it fires, it carries the marker): the
/// steps of the atomic registration (docs/HAZARDS.md H148, H155).
const CASES: &[(&str, bool, bool)] = &[
    ("ws-new:intent-recorded", false, false),
    // P and S/tree built, both private.
    ("ws-new:staged-private", false, false),
    // Phase `branching`, `git update-ref` not run yet; then run.
    ("ws-new:branching-recorded", false, false),
    ("ws-new:branch-made", false, false),
    // Phase `registering` with P's manifest and the id; P renamed to A.
    ("ws-new:registering-recorded", false, false),
    ("ws-new:published", false, false),
    // The sentinel; phase `placing`: the rename not made.
    ("ws-new:sentinel-written", false, false),
    ("ws-new:placing-recorded", false, false),
    // Renamed into place; phase `placed` not recorded, then recorded.
    ("ws-new:renamed-unrecorded", true, true),
    ("ws-new:placed-recorded", true, true),
    // The sentinel and S removed; the record not yet ready.
    ("ws-new:staging-cleared", true, true),
    // The record is ready; ckpt's lock is still on (it goes last).
    ("ws-new:ready-lock-unremoved", true, true),
];

/// One world on the fast path, one on the slow (a CRLF conversion).
fn world_on(seam: &str, slow: bool) -> World {
    let w = World::new(&format!(
        "crash-{}{}",
        seam.trim_start_matches("ws-new:"),
        if slow { "-slow" } else { "" }
    ));
    if slow {
        write(&w.proj(), ".gitattributes", "*.txt eol=crlf\n");
        write(&w.proj(), "lines.txt", "a\nb\n");
        w.git(&w.proj(), &["add", "-A"]);
        w.git(&w.proj(), &["commit", "-q", "-m", "crlf"]);
    }
    w
}

#[test]
fn every_ws_new_seam_is_killed_and_recovered() {
    let mut executed: Vec<&str> = Vec::new();
    for (seam, placed, marked) in CASES {
        // On Windows git makes every checkout.
        let paths: &[bool] = if cfg!(windows) {
            &[true]
        } else {
            &[false, true]
        };
        for &slow in paths {
            eprintln!("== {seam} slow={slow}");
            let w = world_on(seam, slow);
            kill(&w, seam, &[]);
            let ws = w.ws("agent");
            if *seam == "ws-new:ready-lock-unremoved" {
                ready_but_locked_is_cleared(&w);
                continue;
            }
            assert_eq!(creating(&w).len(), 1, "{seam}: the record says creating");
            assert_eq!(ws.exists(), *placed, "{seam}");
            assert_eq!(
                ws.join(".checkpoint-workspace").is_file(),
                *marked,
                "{seam}"
            );
            // The list shows it for what it is.
            let out = w.ckpt(&["ws", "list"]);
            assert!(out.stdout.contains("CREATING"), "{seam}: {}", out.stdout);
            // Reclaim refuses it.
            let out = w.ckpt(&["ws", "reclaim", "agent", "--yes"]);
            assert_eq!(out.code, 1, "{seam}");
            finish_and_check(&w, seam);
            // And the same stop, abandoned: nothing of the run is left but a
            // branch it made and, once it may have been public, its tree.
            let w = world_on(seam, slow);
            kill(&w, seam, &[]);
            let ws = w.ws("agent");
            let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
            assert_eq!(out.code, 0, "{seam}: {}{}", out.stdout, out.stderr);
            assert!(w.records().is_empty(), "{seam}");
            let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
            assert!(!list.contains("locked ckpt "), "{seam}: {list}");
            let staging = w.proj().join(".git/ckpt-staging");
            assert!(
                std::fs::read_dir(&staging).map_or(true, |mut d| d.next().is_none()),
                "{seam}: the private registration is gone"
            );
            // Once the sentinel exists the tree may have been public: it is
            // placed by the abandon if it was not yet (R3.1), never deleted.
            let may_have_been_public =
                *placed || matches!(*seam, "ws-new:sentinel-written" | "ws-new:placing-recorded");
            assert_eq!(
                ws.exists(),
                may_have_been_public,
                "{seam}: a tree that may have been public is kept, nothing else is made"
            );
            assert!(!ws.join(".checkpoint-workspace").exists(), "{seam}");
        }
        executed.push(seam);
    }
    executed.sort_unstable();
    let mut declared: Vec<&str> = checkpoint_store::seam::WS_NEW_CRASH_POINTS.to_vec();
    declared.sort_unstable();
    assert_eq!(executed, declared);
}

#[test]
fn an_unplaced_run_is_abandoned_without_a_trace() {
    for seam in ["ws-new:intent-recorded", "ws-new:staged-private"] {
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

#[test]
fn continue_and_abandon_refuse_a_mismatched_private_registration() {
    let w = World::new("private-path");
    kill(&w, "ws-new:staged-private", &[]);
    let record = creating(&w).pop().unwrap();
    let record_path = w
        .store()
        .join("workspaces")
        .join(format!("{}.json", text(&record, &["workspace_id"])));
    let old = text(&record, &["create", "register", "private"]);
    let kept = w.proj().join("keep-me");
    write(&kept, "file", "keep these bytes");
    let saved = std::fs::read_to_string(&record_path).unwrap();
    // As the record writes a path: each `\` of it twice.
    let written = |path: &str| path.replace('\\', "\\\\");
    assert!(saved.contains(&written(old)));
    std::fs::write(
        &record_path,
        saved.replace(&written(old), &written(kept.to_str().unwrap())),
    )
    .unwrap();

    for mode in ["--continue", "--abandon"] {
        let out = w.ckpt(&["ws", "new", "agent", mode]);
        assert_eq!(out.code_word(), "ws/new-register-failed");
        assert_eq!(
            std::fs::read(kept.join("file")).unwrap(),
            b"keep these bytes"
        );
        assert_eq!(creating(&w).len(), 1);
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
    kill(&w, "ws-new:renamed-unrecorded", &[]);
    let ws = w.ws("agent");
    write(&ws, "NOTES.md", "the owner's work\n");
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    // It stays a git worktree (the registration this run published is
    // kept, its lock removed), described in words.
    assert!(out.stdout.contains("left it registered"), "{}", out.stdout);
    assert!(
        out.stdout.contains("removing it cannot be undone"),
        "{}",
        out.stdout
    );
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
            support::mode_of(&std::fs::metadata(ws.join("NOTES.md")).unwrap()),
            b"the owner's work\n".to_vec(),
        ),
    ));
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(snapshot(&ws), expected, "every file is still there");
    assert_eq!(w.ws_root_names(), ["slot-01"], "nothing aside");
    // The branch this run made is kept, and named.
    assert!(
        out.stdout.contains("was made by this run and is kept"),
        "{}",
        out.stdout
    );
    assert_eq!(
        w.git(&w.proj(), &["rev-parse", "agent"]),
        w.git(&w.proj(), &["rev-parse", "HEAD"])
    );
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    assert!(!list.contains("locked ckpt "), "{list}");

    // Registered with git, provably this run's: `--abandon` lets go of it
    // (kept, registered, unlocked); `--continue` would have finished it.
    let w = World::new("abandon-attached");
    kill(&w, "ws-new:placed-recorded", &[]);
    abandon_lets_go(&w, "attached");
    let w = World::new("continue-attached");
    kill(&w, "ws-new:placed-recorded", &[]);
    finish_and_check(&w, "attached");
}

/// A second `--continue` or `--abandon` while one runs is refused, not
/// interleaved (review finding 8).
#[test]
fn a_resume_while_another_runs_is_busy() {
    let w = World::new("resume-busy");
    kill(&w, "ws-new:staged-private", &[]);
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
    for seam in ["ws-new:intent-recorded", "ws-new:placed-recorded"] {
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

/// (No script can stand for `git.exe` on Windows.)
///
/// A git that fails `worktree add` the way `wrapper` says (a shell snippet
/// run instead of git for that subcommand, `$real` being the real git), on
/// PATH for one command.
#[cfg(unix)]
fn with_wrapped_git(w: &World, wrapper: &str) -> Vec<(&'static str, String)> {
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
    let script = bin.join("git");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nreal={real}\ncase \" $* \" in *\" update-ref \"*) {wrapper} ;; \
             *) exec \"$real\" \"$@\" ;; esac\n",
            real = real.trim()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    vec![(
        "PATH",
        format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
    )]
}

/// Review 4, finding 4: a placement whose rename did not land (the run
/// stopped right after recording it, or a power loss undid an unsynced one)
/// leaves the tree, with whatever was written into it, in the staging
/// container under the placing sentinel. It is placed, never deleted; a
/// target taken meanwhile refuses with both kept.
#[test]
fn a_tree_whose_placement_did_not_land_is_placed_not_deleted() {
    let staged = |w: &World| -> std::path::PathBuf {
        let record = creating(w).remove(0);
        std::path::PathBuf::from(text(&record, &["create", "staging"])).join("tree")
    };
    let w = World::new("placing-continue");
    kill(&w, "ws-new:placing-recorded", &[]);
    write(&staged(&w), "mine.txt", "owner data\n");
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let ws = w.ws("agent");
    assert_eq!(
        std::fs::read_to_string(ws.join("mine.txt")).unwrap(),
        "owner data\n"
    );
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "?? mine.txt\n");
    assert_eq!(w.ws_root_names(), ["slot-01"]);

    let w = World::new("placing-abandon");
    kill(&w, "ws-new:placing-recorded", &[]);
    write(&staged(&w), "mine.txt", "owner data\n");
    let ws = w.ws("agent");
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        std::fs::read_to_string(ws.join("mine.txt")).unwrap(),
        "owner data\n"
    );
    assert!(w.records().is_empty());
    assert_eq!(w.ws_root_names(), ["slot-01"], "nothing in staging");

    let w = World::new("placing-blocked");
    kill(&w, "ws-new:placing-recorded", &[]);
    let tree = staged(&w);
    let target = w.ws("agent");
    write(&target, "other.txt", "someone else\n");
    // `--continue` stops with both kept; `--abandon` lets go and keeps both
    // (the staged tree may have been public: never deleted, R3.1).
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/new-placing-blocked");
    assert!(tree.join("README.md").is_file(), "the staged tree stays");
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert_eq!(out.code, 0, "{said}");
    assert!(
        said.contains(tree.to_str().unwrap()),
        "says where it is: {said}"
    );
    assert!(tree.join("README.md").is_file(), "the staged tree stays");
    assert!(target.join("other.txt").is_file());
    assert!(w.records().is_empty());
}

/// Review 4, finding 3: `--abandon` always says where a tree it keeps is,
/// even one whose marker is gone.
#[test]
fn abandon_names_a_kept_tree_without_its_marker() {
    let w = World::new("markerless");
    kill(&w, "ws-new:renamed-unrecorded", &[]);
    let ws = w.ws("agent");
    std::fs::remove_file(ws.join(".checkpoint-workspace")).unwrap();
    write(&ws, "mine.txt", "owner data\n");
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains(ws.to_str().unwrap()), "{}", out.stdout);
    assert!(out.stdout.contains("is kept"), "{}", out.stdout);
    assert_eq!(
        std::fs::read_to_string(ws.join("mine.txt")).unwrap(),
        "owner data\n"
    );
}

/// Review 4, finding 6: a refusal another attempt may not meet (here a git
/// that fails without writing anything) keeps the record; the next
/// `--continue` finishes.
#[cfg(unix)]
#[test]
fn a_transient_git_failure_keeps_the_record() {
    let w = World::new("transient");
    kill(&w, "ws-new:staged-private", &[]);
    // The branch's `git update-ref` fails (a ref store busy).
    let env = with_wrapped_git(&w, "echo 'fatal: cannot lock ref: File busy' >&2; exit 128");
    let out = w.ckpt_env(&env, &["ws", "new", "agent", "--continue"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/new-git-failed");
    assert_eq!(creating(&w).len(), 1, "the record stays");
    assert!(!w.ws("agent").exists(), "nothing was published");
    finish_and_check(&w, "after git answered again");
}

/// R5 (W2): a slow-path run stopped before `git worktree add`; the owner
/// then made a worktree of their own at that path, on the same new branch
/// at the same commit, and started work in it (untracked files). The
/// interrupted add never ran (hooks are off, git writes no untracked
/// files), yet `--continue` recognises the owner's tree as "the
/// interrupted `git worktree add` had finished", writes ckpt's marker into
/// it and registers it as the workspace.
#[test]
fn review_r5_slow_resume_adopts_a_hand_made_worktree_with_untracked_work() {
    let w = World::new("rv5-adopt");
    write(&w.proj(), ".gitattributes", "*.txt eol=crlf\n");
    write(&w.proj(), "lines.txt", "a\nb\n");
    w.git(&w.proj(), &["add", "-A"]);
    w.git(&w.proj(), &["commit", "-q", "-m", "crlf"]);
    kill(&w, "ws-new:intent-recorded", &[]);
    let record = creating(&w).remove(0);
    let target = std::path::PathBuf::from(text(&record, &["path"]));
    assert!(!target.exists());
    w.git(
        &w.proj(),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "agent",
            target.to_str().unwrap(),
            "HEAD",
        ],
    );
    write(&target, "notes/mine.md", "the owner's own work\n");
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    eprintln!("exit {}: {said}", out.code);
    assert!(
        !target.join(".checkpoint-workspace").exists(),
        "the owner's hand-made worktree (with untracked work) was adopted as ckpt's own: {said}"
    );
}

/// A branch of the planned name made meanwhile (before this run's
/// create-only `git update-ref`): the run never takes it. `--continue`
/// refuses, keeping everything; `--abandon` removes what this run made in
/// private and leaves that branch alone.
#[test]
fn a_branch_made_meanwhile_is_never_taken() {
    let w = World::new("branch-race");
    kill(&w, "ws-new:staged-private", &[]);
    w.git(&w.proj(), &["branch", "agent", "HEAD~1"]);
    let one = w.git(&w.proj(), &["rev-parse", "HEAD~1"]);
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/new-branch-exists");
    assert_eq!(creating(&w).len(), 1, "the record stays");
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(w.records().is_empty());
    assert!(w.ws_root_names().is_empty(), "{:?}", w.ws_root_names());
    assert_eq!(w.git(&w.proj(), &["rev-parse", "agent"]), one);
}

/// The owner replaced the placed tree's `.git` with a repository of their
/// own (`rm .git && git init`): not this run's (R2.2: the two-way link is
/// broken). `--continue` names only `--abandon`; `--abandon` lets go: the
/// owner's repository and every file are kept, ckpt's lock and marker go.
#[test]
fn an_owners_git_init_in_the_tree_does_not_strand_it() {
    let w = World::new("foreign-git");
    kill(&w, "ws-new:placed-recorded", &[]);
    let ws = w.ws("agent");
    std::fs::remove_file(ws.join(".git")).unwrap();
    w.git(&ws, &["init", "-q"]);
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert_eq!(out.code, 1, "{said}");
    assert_eq!(out.code_word(), "ws/new-not-ours", "{said}");
    assert!(
        said.contains("--abandon") && !said.contains("reclaim"),
        "{said}"
    );
    assert_eq!(creating(&w).len(), 1, "the record stays for --abandon");
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert_eq!(out.code, 0, "{said}");
    assert!(w.records().is_empty(), "unregistered");
    assert!(ws.join(".git").is_dir() && ws.join("README.md").is_file());
    assert!(!ws.join(".checkpoint-workspace").exists());
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    assert!(!list.contains("locked ckpt "), "{list}");
}

/// The marker went from the placed tree (`git clean -fdx`) after git was
/// attached: the design gives a tree without this run's marker no proof
/// (H162's rule, now for `ws new` too), so `--continue` refuses and names
/// `--abandon`, which lets go and keeps everything.
#[test]
fn a_registered_tree_without_its_marker_is_let_go_not_finished() {
    let w = World::new("cleaned");
    kill(&w, "ws-new:placed-recorded", &[]);
    let ws = w.ws("agent");
    w.git(&ws, &["clean", "-q", "-fdx"]);
    assert!(!ws.join(".checkpoint-workspace").exists());
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    assert_eq!(
        out.code_word(),
        "ws/new-not-ours",
        "{}{}",
        out.stdout,
        out.stderr
    );
    abandon_lets_go(&w, "after git clean");
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
}

/// Stopped right after publication (A is visible to git, locked; the tree
/// still private): `--abandon` takes the pristine registration back and
/// removes everything private; the branch this run made is kept and named (on
/// Windows its log proves who made it, and it goes too).
#[test]
fn abandon_after_publication_takes_back_the_pristine_registration() {
    let w = World::new("abandon-published");
    write(&w.proj(), ".gitattributes", "*.txt eol=crlf\n");
    write(&w.proj(), "lines.txt", "a\nb\n");
    w.git(&w.proj(), &["add", "-A"]);
    w.git(&w.proj(), &["commit", "-q", "-m", "crlf"]);
    kill(&w, "ws-new:published", &[]);
    let target = std::path::PathBuf::from(text(&creating(&w)[0], &["path"]));
    assert!(
        !target.exists(),
        "nothing is at the target before it is whole"
    );
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    assert!(
        list.contains("locked ckpt "),
        "published under the run's lock: {list}"
    );
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert_eq!(out.code, 0, "{said}");
    let branch = if cfg!(windows) {
        "removed branch agent"
    } else {
        "was made by this run and is kept"
    };
    assert!(said.contains(branch), "{said}");
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    assert!(
        !list.contains("locked")
            && list.lines().filter(|l| l.starts_with("worktree ")).count() == 1,
        "{list}"
    );
    assert!(creating(&w).is_empty());
    assert!(w.ws_root_names().is_empty(), "{:?}", w.ws_root_names());
    let branches = w.git(&w.proj(), &["branch", "--list", "agent"]);
    assert_eq!(branches.contains("agent"), !cfg!(windows), "{branches}");
}

/// H168: a run killed after it published its registration, before its
/// tree may have been public, with a staged file then emptied (what a power
/// loss can leave of a tree that was never synced). Resumed in the same
/// boot the staged tree is taken up (nothing of it can have been lost
/// there), and git shows the emptied file; resumed in another boot it is
/// built again from the store: the exact checkout, clean. On Windows the
/// staged tree is compared with the commit first, so it is built again in the
/// same boot too.
#[test]
fn a_staged_tree_torn_in_another_boot_is_built_again() {
    let limit = std::time::Duration::from_secs(120);
    let boot = |id: &str| {
        vec![
            ("CHECKPOINT_ALLOW_CRASH_POINTS", "1".to_string()),
            ("CHECKPOINT_TEST_BOOT_ID", id.to_string()),
        ]
    };
    for (later, rebuilt) in [("boot-A", cfg!(windows)), ("boot-B", true)] {
        let w = World::new(&format!("torn-{later}"));
        let commit = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
        let mut env = boot("boot-A");
        env.push(("CHECKPOINT_CRASH_AT", "ws-new:published".to_string()));
        let out = w.ckpt_within(&env, &["ws", "new", "agent"], limit);
        assert!(
            out.stdout.contains("CRASH-POINT ws-new:published"),
            "{}{}",
            out.stdout,
            out.stderr
        );
        let record = &creating(&w)[0];
        assert_eq!(text(record, &["create", "boot_id"]), "boot-A");
        let target = std::path::PathBuf::from(text(record, &["path"]));
        let staging = w
            .ws_root_names()
            .into_iter()
            .find(|n| n.starts_with(".ckpt-wsnew-"))
            .expect("the staging container");
        let torn = target
            .parent()
            .unwrap()
            .join(staging)
            .join("tree/README.md");
        std::fs::write(&torn, "").unwrap();
        let out = w.ckpt_within(
            &boot(later),
            &["ws", "new", "agent", "--continue", "--json"],
            limit,
        );
        assert_eq!(out.code, 0, "{later}: {}{}", out.stdout, out.stderr);
        let doc = out.json();
        assert_eq!(text(&doc, &["workspace", "state"]), "ready", "{later}");
        let status = w.git(&target, &["status", "--porcelain"]);
        if rebuilt {
            assert_eq!(snapshot(&target), w.git_checkout_snapshot(&commit));
            assert_eq!(status, "", "{later}");
            assert_eq!(text(&doc, &["workspace", "create", "boot_id"]), later);
        } else {
            assert_eq!(std::fs::read(target.join("README.md")).unwrap(), b"");
            assert!(status.contains("README.md"), "{later}: {status}");
        }
        assert!(creating(&w).is_empty(), "{later}");
        assert_eq!(w.ws_root_names(), ["slot-01"], "{later}");
    }
}

/// H168: a new tree gets the filesystem barrier only with `--sync`, and
/// the record says which, with the boot it was written in (both paths).
#[test]
fn the_tree_is_synced_only_with_sync() {
    use checkpoint_format::JsonValue;
    let w = World::new("sync");
    let boot = checkpoint_workspace::registry::current_boot_id().expect("a boot id");
    let out = w.ckpt(&["ws", "new", "both", "--sync", "--no-sync"]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    let cases = [
        ("plain", &[][..], false),
        ("old-flag", &["--no-sync"][..], false),
        ("synced", &["--sync"][..], true),
        // The slow path (a CRLF conversion, committed below).
        ("slow", &[][..], false),
        ("slow-synced", &["--sync"][..], true),
    ];
    for (name, flags, synced) in cases {
        if name == "slow" {
            write(&w.proj(), ".gitattributes", "*.txt eol=crlf\n");
            write(&w.proj(), "lines.txt", "a\nb\n");
            w.git(&w.proj(), &["add", "-A"]);
            w.git(&w.proj(), &["commit", "-q", "-m", "crlf"]);
        }
        let mut args = vec![name];
        args.extend_from_slice(flags);
        let doc = w.new_ws(&args);
        let slow = name.starts_with("slow") || cfg!(windows);
        assert_eq!(
            support::get(&doc, &["method"]),
            &JsonValue::from(if slow { "git" } else { "fast" })
        );
        assert_eq!(
            support::get(&doc, &["synced"]),
            &JsonValue::Bool(synced),
            "{name}"
        );
        assert_eq!(
            support::get(&doc, &["workspace", "create", "tree_synced"]),
            &JsonValue::Bool(synced),
            "{name}"
        );
        assert_eq!(text(&doc, &["workspace", "create", "boot_id"]), boot);
        let ws = w.ws(name);
        let commit = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
        assert_eq!(snapshot(&ws), w.git_checkout_snapshot(&commit), "{name}");
        assert_eq!(w.git(&ws, &["status", "--porcelain"]), "", "{name}");
    }
}
