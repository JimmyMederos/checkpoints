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

#[path = "ws_new_crash/review_r6.rs"]
mod review_r6;
#[path = "ws_new_crash/review_r7.rs"]
mod review_r7;
#[path = "ws_new_crash/review_r8.rs"]
mod review_r8;
#[path = "ws_new_crash/review_r9.rs"]
mod review_r9;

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

/// (seam, the tree is there when it fires, it carries the marker)
const CASES: &[(&str, bool, bool)] = &[
    ("ws-new:intent-recorded", false, false),
    ("ws-new:staged-unplaced", false, false),
    // The sentinel is durable, the rename not made (as after a power loss
    // that undid an unsynced one): the next run places it.
    ("ws-new:placing-recorded", false, false),
    ("ws-new:placed-git-unattached", true, true),
    // The fast path's attach: the prepared index written under ckpt's own
    // name, not linked yet (H158); filled in the scratch, the `.git` not
    // moved (H157); moved, `repair` not run.
    ("ws-new:index-written-unlinked", true, true),
    ("ws-new:git-indexed-unmoved", true, true),
    ("ws-new:git-moved-unrepaired", true, true),
    // The slow path only (`git worktree add`): the worktree is made under
    // this run's lock, the marker not yet written. The resume tells it by
    // the lock (review round 5, finding 3).
    // The slow path only, which checks out in its private scratch: nothing is
    // at the target until the whole tree is renamed there.
    ("ws-new:git-added-unmarked", false, false),
    // The marker excluded from git, not written yet (H159).
    ("ws-new:excluded-unmarked", false, false),
    ("ws-new:marked-unplaced", false, false),
    // Renamed into place, git not pointed at it yet.
    ("ws-new:placed-unrepaired", true, true),
    ("ws-new:attached-record-unfinished", true, true),
    // The record is ready; ckpt's lock is still on (review round 8: it goes
    // last). The next ckpt command that reads the record removes it.
    ("ws-new:ready-lock-unremoved", true, true),
];

/// The seams only the slow path (`git worktree add`) reaches.
const SLOW_ONLY: &[&str] = &[
    "ws-new:git-added-unmarked",
    "ws-new:excluded-unmarked",
    "ws-new:marked-unplaced",
    "ws-new:placed-unrepaired",
];

#[test]
fn every_ws_new_seam_is_killed_and_recovered() {
    let mut executed: Vec<&str> = Vec::new();
    for (seam, placed, marked) in CASES {
        eprintln!("== {seam}");
        let w = World::new(&format!("crash-{}", seam.trim_start_matches("ws-new:")));
        if SLOW_ONLY.contains(seam) {
            write(&w.proj(), ".gitattributes", "*.txt eol=crlf\n");
            write(&w.proj(), "lines.txt", "a\nb\n");
            w.git(&w.proj(), &["add", "-A"]);
            w.git(&w.proj(), &["commit", "-q", "-m", "crlf"]);
        }
        kill(&w, seam, &[]);
        let ws = w.ws("agent");
        if *seam == "ws-new:ready-lock-unremoved" {
            ready_but_locked_is_cleared(&w);
            executed.push(seam);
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
    assert_eq!(w.ws_root_names(), ["slot-01"], "nothing aside");
    // The name is free again (the branch was never made).
    let out = w.ckpt(&["ws", "new", "agent2", "--branch", "agent", "--no-sync"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);

    // Registered with git, provably this run's: `--abandon` lets go of it
    // (kept, registered, unlocked); `--continue` would have finished it.
    let w = World::new("abandon-attached");
    kill(&w, "ws-new:attached-record-unfinished", &[]);
    abandon_lets_go(&w, "attached");
    let w = World::new("continue-attached");
    kill(&w, "ws-new:attached-record-unfinished", &[]);
    finish_and_check(&w, "attached");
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

/// A git that fails `worktree add` the way `wrapper` says (a shell snippet
/// run instead of git for that subcommand, `$real` being the real git), on
/// PATH for one command.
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
            "#!/bin/sh\nreal={real}\ncase \" $* \" in *\" worktree add \"*) {wrapper} ;; \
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
    write(&w.ws("agent"), "other.txt", "someone else\n");
    for flag in ["--continue", "--abandon"] {
        let out = w.ckpt(&["ws", "new", "agent", flag]);
        assert_eq!(out.code, 1, "{flag}: {}{}", out.stdout, out.stderr);
        assert_eq!(out.code_word(), "ws/new-placing-blocked", "{flag}");
        assert!(
            tree.join("README.md").is_file(),
            "{flag}: the staged tree stays"
        );
        assert!(w.ws("agent").join("other.txt").is_file());
    }
}

/// Review 4, finding 1: the owner's `git init` in a placed tree is not
/// git registering it: the tree is let go of (every file, their `.git`
/// included, kept), not stuck as `creating`.
#[test]
fn an_owners_git_init_in_the_tree_does_not_strand_it() {
    let w = World::new("foreign-git");
    kill(&w, "ws-new:placed-git-unattached", &[]);
    let ws = w.ws("agent");
    w.git(&ws, &["init", "-q"]);
    // Since round 8 a `.git` that is not the run's registration makes the
    // tree not this run's: `--continue` names only `--abandon`.
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert_eq!(out.code, 1, "{said}");
    assert!(
        said.contains("--abandon") && !said.contains("reclaim"),
        "{said}"
    );
    assert_eq!(creating(&w).len(), 1, "the record stays for --abandon");
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert_eq!(out.code, 0, "{said}");
    assert!(
        said.contains("not a git worktree") && said.contains("a .git of its own"),
        "{said}"
    );
    assert!(!said.contains("git has registered it"), "{said}");
    assert!(w.records().is_empty(), "unregistered");
    assert!(ws.join(".git").is_dir() && ws.join("README.md").is_file());
}

/// Review 4, finding 2, as round 8 leaves it: a registered tree whose
/// marker went (`git clean -fdx` after git attached it). ckpt's lock is on
/// until the record is ready, so the registration is provably this run's:
/// `--continue` writes the marker again and finishes; `--abandon` lets go of
/// it instead.
#[test]
fn a_registered_tree_without_its_marker_is_finished_by_its_lock() {
    let w = World::new("cleaned");
    kill(&w, "ws-new:attached-record-unfinished", &[]);
    let ws = w.ws("agent");
    w.git(&ws, &["clean", "-q", "-fdx"]);
    assert!(!ws.join(".checkpoint-workspace").exists());
    finish_and_check(&w, "after git clean");
    let w = World::new("cleaned-abandon");
    kill(&w, "ws-new:attached-record-unfinished", &[]);
    w.git(&w.ws("agent"), &["clean", "-q", "-fdx"]);
    abandon_lets_go(&w, "after git clean");
}

/// Review 4, finding 3: `--abandon` always says where a tree it keeps is,
/// even one whose marker is gone.
#[test]
fn abandon_names_a_kept_tree_without_its_marker() {
    let w = World::new("markerless");
    kill(&w, "ws-new:placed-git-unattached", &[]);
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
#[test]
fn a_transient_git_failure_keeps_the_record() {
    let w = World::new("transient");
    kill(&w, "ws-new:placed-git-unattached", &[]);
    let env = with_wrapped_git(
        &w,
        "echo 'fatal: Unable to create index.lock: File busy' >&2; exit 128",
    );
    let out = w.ckpt_env(&env, &["ws", "new", "agent", "--continue"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/new-git-failed");
    assert_eq!(creating(&w).len(), 1, "the record stays");
    assert!(w.ws("agent").join(".checkpoint-workspace").is_file());
    finish_and_check(&w, "after git answered again");
}

/// Review 4, finding 7: a branch an interrupted `git worktree add` made
/// (before it registered anything) is named, and left alone.
#[test]
fn a_branch_left_by_an_interrupted_worktree_add_is_named() {
    let w = World::new("branch-left");
    kill(&w, "ws-new:placed-git-unattached", &[]);
    let env = with_wrapped_git(
        &w,
        "\"$real\" branch agent HEAD; echo 'fatal: killed after the branch' >&2; exit 128",
    );
    let out = w.ckpt_env(&env, &["ws", "new", "agent", "--continue"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        format!("{}{}", out.stdout, out.stderr).contains("The branch agent exists"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("The branch agent exists"),
        "{}",
        out.stdout
    );
    assert!(w
        .git(&w.proj(), &["branch", "--list", "agent"])
        .contains("agent"));
}

/// R4 (ws new): git refuses the branch because someone made `agent`
/// meanwhile, with a commit of their own that no other ref holds. The
/// refusal says the branch "exists (an interrupted `git worktree add` may
/// have made it)" and that `git branch -D agent` removes it "if it is not
/// wanted": `-D` deletes an unmerged branch, so following it leaves that
/// commit on no ref.
#[test]
fn review_r4_ws_new_advises_branch_d_of_someone_elses_branch() {
    let w = World::new("rv4-branch-d");
    kill(&w, "ws-new:placed-git-unattached", &[]);
    let proj = w.proj();
    w.git(&proj, &["checkout", "-q", "-b", "agent"]);
    write(&proj, "theirs.txt", "someone else's work\n");
    w.git(&proj, &["add", "theirs.txt"]);
    w.git(&proj, &["commit", "-q", "-m", "their work"]);
    let theirs = w.git(&proj, &["rev-parse", "HEAD"]).trim().to_string();
    w.git(&proj, &["checkout", "-q", "main"]);
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    eprintln!("continue: exit {}: {said}", out.code);
    let Some(at) = said.find("branch -D") else {
        return;
    };
    // Follow it as printed.
    let common = proj.join(".git");
    let line = &said[at..];
    eprintln!("advice: {}", &line[..line.find('`').unwrap_or(line.len())]);
    w.git(&common, &["branch", "-D", "agent"]);
    let holders = w.git(
        &proj,
        &["for-each-ref", "--contains", &theirs, "--format=%(refname)"],
    );
    assert!(
        !holders.trim().is_empty(),
        "following the printed `branch -D` left their commit {theirs} on no ref"
    );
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

/// R5 (W1): the branch an interrupted `worktree add` left, at the plan's
/// commit, that the owner has since checked out in a worktree of their own.
/// `ws new --abandon` offers `update-ref -d` for it (the tip is the plan's
/// commit) without asking whether a worktree has it checked out; following
/// it leaves that worktree on a branch that does not exist (git shows every
/// file as a new staged file, `git log` fails).
#[test]
fn review_r5_ws_new_offers_update_ref_d_of_a_checked_out_branch() {
    let w = World::new("rv5-upd-ref");
    kill(&w, "ws-new:placed-git-unattached", &[]);
    let env = with_wrapped_git(
        &w,
        "\"$real\" branch agent HEAD; echo 'fatal: killed after the branch' >&2; exit 128",
    );
    let out = w.ckpt_env(&env, &["ws", "new", "agent", "--continue"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let theirs = w.base.join("theirs");
    w.git(
        &w.proj(),
        &["worktree", "add", "-q", theirs.to_str().unwrap(), "agent"],
    );
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    eprintln!("exit {}: {said}", out.code);
    let Some(at) = said.find("update-ref -d") else {
        return;
    };
    let rest = &said[at + "update-ref -d ".len()..];
    let args: Vec<&str> = rest.split('`').next().unwrap().split_whitespace().collect();
    let refname = args[0].trim_matches('\'');
    let old = args[1].trim_matches('\'');
    w.git(&w.proj().join(".git"), &["update-ref", "-d", refname, old]);
    let log = w.git_out(&theirs, &["rev-parse", "--verify", "HEAD"]);
    assert_eq!(
        log.code,
        0,
        "following the printed update-ref -d left {} on a branch that no longer exists",
        theirs.display()
    );
}

/// Round 5, finding 3, as the hardening leaves it: a slow-path run stopped
/// right after its `git worktree add`, which now checks out in the run's
/// private scratch. Nothing is at the target; `--abandon` removes that
/// never-placed checkout and the run's lock with it, and keeps the branch.
#[test]
fn review_r5_abandon_after_the_add_unlocks_and_keeps_the_worktree() {
    let w = World::new("rv5-abandon-added");
    write(&w.proj(), ".gitattributes", "*.txt eol=crlf\n");
    write(&w.proj(), "lines.txt", "a\nb\n");
    w.git(&w.proj(), &["add", "-A"]);
    w.git(&w.proj(), &["commit", "-q", "-m", "crlf"]);
    kill(&w, "ws-new:git-added-unmarked", &[]);
    let target = std::path::PathBuf::from(text(&creating(&w)[0], &["path"]));
    assert!(
        !target.exists(),
        "nothing is at the target before it is whole"
    );
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    assert!(
        list.contains("locked ckpt "),
        "made under the run's lock: {list}"
    );
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert_eq!(out.code, 0, "{said}");
    assert!(said.contains("was never placed"), "{said}");
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    assert!(!list.contains("locked"), "{list}");
    assert!(creating(&w).is_empty());
    assert!(w.ws_root_names().is_empty(), "{:?}", w.ws_root_names());
    assert!(w
        .git(&w.proj(), &["branch", "--list", "agent"])
        .contains("agent"));
}
