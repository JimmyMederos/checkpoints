//! Real-process kill proofs for `ckpt ws restore` (docs/HAZARDS.md H140).
//!
//! Every crash seam in `checkpoint_format::seam::WS_RESTORE_CRASH_POINTS` is
//! armed in a child `ckpt` (`CHECKPOINT_ALLOW_CRASH_POINTS=1` plus
//! `CHECKPOINT_CRASH_AT=<seam>`), which is killed at that exact boundary. The
//! parent then checks what a cold reader finds: the target holds nothing,
//! or the whole verified tree, never part of one; the record says
//! `restoring`; the rescue head is unstamped (GC cannot age it out while the
//! restore is unfinished). The next `ckpt ws restore --yes` resumes or
//! finishes it, ending with the exact tree, the ready record and, for a
//! linked worktree, git registered again; a staging directory a crash left is
//! named with the command that removes it, and never removed for you.
//!
//! The executed set is asserted equal to the declared slice.
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

#[path = "cli/ws_restore_support.rs"]
mod support;

use std::fs;
use std::path::PathBuf;

use checkpoint_format::JsonValue;
use support::{names, project_snapshot, record_state, staging_in, stamped, Entry};
use ws_sandbox::{get, git, git_available, json, repo, text, with_origin, write, Sandbox};

struct World {
    sb: Sandbox,
    name: &'static str,
    tree: PathBuf,
    id: String,
    expected: Vec<(String, Entry)>,
    main: Option<PathBuf>,
    status: Vec<String>,
}

fn plain_world(tag: &str) -> World {
    let sb = Sandbox::new(tag);
    let tree = sb.tree("alpha");
    write(&tree, "bin/tool", "#!/bin/sh\n");
    support::chmod(&tree.join("bin/tool"), 0o755);
    let id = sb.adopt(&tree);
    let expected = project_snapshot(&tree, &["target"]);
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    World {
        sb,
        name: "alpha",
        tree,
        id,
        expected,
        main: None,
        status: Vec::new(),
    }
}

fn porcelain(tree: &std::path::Path) -> Vec<String> {
    let mut lines: Vec<String> = git(tree, &["status", "--porcelain"])
        .lines()
        .map(str::to_string)
        .collect();
    lines.sort();
    lines
}

fn git_world(tag: &str) -> World {
    let sb = Sandbox::new(tag);
    let main = repo(&sb, "main");
    with_origin(&sb, &main, "main");
    let tree = sb.ws_dir().join("wt1");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            tree.to_str().unwrap(),
        ],
    );
    git(&tree, &["push", "-q", "origin", "feature"]);
    ws_sandbox::dirty(&tree);
    let id = sb.adopt(&tree);
    let expected = project_snapshot(&tree, &["target"]);
    let status = porcelain(&tree);
    let out = sb.ckpt(&["ws", "reclaim", "wt1", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    World {
        sb,
        name: "wt1",
        tree,
        id,
        expected,
        main: Some(main),
        status,
    }
}

/// Kill a restore at `seam`, check the cold state, recover, check the end.
fn kill_and_recover(w: &World, seam: &str, placed: bool) {
    let out = w.sb.ckpt_crash(seam, &["ws", "restore", w.name, "--yes"]);
    assert_ne!(out.code, 0, "{seam}: the process should have been killed");
    assert!(
        out.stdout.contains(&format!("CRASH-POINT {seam}")),
        "{seam}: {}{}",
        out.stdout,
        out.stderr
    );

    // The cold reader: nothing at the target, or the whole verified tree.
    if placed {
        assert_eq!(project_snapshot(&w.tree, &[]), w.expected, "{seam}");
        assert!(w.tree.join(".checkpoint-workspace").exists(), "{seam}");
    } else {
        assert!(
            !w.tree.exists(),
            "{seam}: nothing is placed before the rename"
        );
    }
    assert_eq!(record_state(&w.sb, &w.id), "restoring", "{seam}");
    assert!(
        !stamped(&w.sb, &w.id),
        "{seam}: the rescue is unstamped while restoring"
    );
    let left = staging_in(&w.sb.ws_dir());
    // `ws list` says what to do.
    let list = w.sb.ckpt(&["ws", "list"]);
    assert!(list.stdout.contains("RESTORING"), "{seam}: {}", list.stdout);
    assert!(
        list.stdout.contains("ws restore"),
        "{seam}: {}",
        list.stdout
    );

    // Recovery: the next run resumes or finishes.
    let again = w.sb.ckpt(&["ws", "restore", w.name, "--yes", "--json"]);
    assert_eq!(again.code, 0, "{seam}: {}{}", again.stdout, again.stderr);
    let doc = json(&again);
    assert_eq!(get(&doc, &["resumed"]), &JsonValue::Bool(true), "{seam}");
    assert_eq!(project_snapshot(&w.tree, &[]), w.expected, "{seam}");
    assert_eq!(record_state(&w.sb, &w.id), "ready", "{seam}");
    assert!(!stamped(&w.sb, &w.id), "{seam}");
    // An earlier attempt's staging is named, with its command, and left.
    let leftovers: Vec<&str> = get(&doc, &["leftovers"])
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let left_now: Vec<String> = staging_in(&w.sb.ws_dir())
        .into_iter()
        .filter(|n| !n.ends_with("-git"))
        .collect();
    // A container that still holds something is never removed for you; an
    // empty one (left by a crash after its rename) is `rmdir`ed.
    let holding: Vec<String> = left
        .into_iter()
        .filter(|n| !n.ends_with("-git"))
        .filter(|n| !names(&w.sb.ws_dir().join(n)).is_empty())
        .collect();
    assert_eq!(
        left_now, holding,
        "{seam}: nothing removes another run's staging"
    );
    assert_eq!(leftovers.len(), left_now.len(), "{seam}: {leftovers:?}");
    // What the report says is left is what is left (review F5).
    let notes = format!("{:?}", get(&doc, &["notes"]));
    assert_eq!(
        notes.contains(support::REMOVES_A_FOLDER),
        !left_now.is_empty(),
        "{seam}: {notes}"
    );
    for path in &leftovers {
        fs::remove_dir_all(path).unwrap();
    }
    if let Some(main) = &w.main {
        assert!(
            git(main, &["worktree", "list"]).contains("[feature]"),
            "{seam}: registered again"
        );
        assert_eq!(porcelain(&w.tree), w.status, "{seam}");
        assert_eq!(text(&doc, &["git", "kind"]), "attached", "{seam}: {doc:?}");
        assert_eq!(names(&main.join(".git/worktrees")), ["wt1"], "{seam}");
    }
    assert_eq!(staging_in(&w.sb.ws_dir()), Vec::<String>::new(), "{seam}");
}

/// Killed after the ready record, before the unlock: the workspace is
/// ready and attached, its registration still carries the restore's lock.
/// `ws list` only says so; `ws release` (a verb that writes) removes it.
fn ready_but_locked(w: &World, seam: &str) {
    let out = w.sb.ckpt_crash(seam, &["ws", "restore", w.name, "--yes"]);
    assert!(
        out.stdout.contains(&format!("CRASH-POINT {seam}")),
        "{}",
        out.stdout
    );
    assert_eq!(record_state(&w.sb, &w.id), "ready", "{seam}");
    let main = w.main.clone().unwrap();
    let locked = || {
        git(&main, &["worktree", "list", "--porcelain"])
            .lines()
            .any(|l| l.starts_with("locked ckpt "))
    };
    assert!(locked(), "{seam}: still locked");
    let list = w.sb.ckpt(&["ws", "list"]);
    assert!(
        list.stdout.contains("ckpt's own lock is still on"),
        "{}",
        list.stdout
    );
    assert!(locked(), "{seam}: a read changes nothing");
    let out = w.sb.ckpt(&["ws", "release", w.name]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!locked(), "{seam}: removed by the verb that writes");
    assert_eq!(porcelain(&w.tree), w.status, "{seam}");
}

/// (seam, git world?, is the tree placed when it fires?)
const CASES: &[(&str, bool, bool)] = &[
    // The intent is recorded and the rescue unstamped; nothing is staged.
    ("ws-restore:intent-recorded-nothing-staged", false, false),
    // A linked worktree: the registration it will make is named, too.
    ("ws-restore:registration-named-nothing-staged", true, false),
    // Files written into the private staging tree, not yet verified: a
    // half-written tree exists, but only there.
    ("ws-restore:files-written-unverified", false, false),
    // Verified, marked, its identity recorded; not renamed.
    ("ws-restore:staged-recorded-unplaced", false, false),
    // Files only: renamed into place; the record still says `staged`.
    ("ws-restore:placed-record-unfinished", false, true),
    // A linked worktree, through the atomic registration: phase
    // `registering` (P's manifest and id recorded); P published as A.
    ("ws-restore:registering-recorded", true, false),
    ("ws-restore:published", true, false),
    // The sentinel; phase `placing`: the rename not made.
    ("ws-restore:sentinel-written", true, false),
    ("ws-restore:placing-recorded", true, false),
    // Renamed into place; phase `placed` not recorded, then recorded.
    ("ws-restore:renamed-unrecorded", true, true),
    ("ws-restore:placed-recorded", true, true),
    // The sentinel and S removed; the record not yet ready (both paths).
    ("ws-restore:staging-cleared", true, true),
    // The record is ready; the restore's lock is still on (it goes last).
    ("ws-restore:ready-lock-unremoved", true, true),
];

/// Every declared seam is killed and recovered here, and nothing else is
/// claimed: the executed names equal `WS_RESTORE_CRASH_POINTS` exactly.
#[test]
fn every_ws_restore_seam_is_killed_and_recovered() {
    let mut executed: Vec<&str> = Vec::new();
    for (seam, needs_git, placed) in CASES {
        eprintln!("== {seam}");
        if *needs_git && !git_available() {
            eprintln!("SKIPPED {seam}: no git");
        } else {
            let tag = format!("rcrash-{}", seam.trim_start_matches("ws-restore:"));
            let world = if *needs_git {
                git_world(&tag)
            } else {
                plain_world(&tag)
            };
            if *seam == "ws-restore:ready-lock-unremoved" {
                ready_but_locked(&world, seam);
            } else {
                kill_and_recover(&world, seam, *placed);
            }
        }
        executed.push(seam);
    }
    executed.sort_unstable();
    let mut declared: Vec<&str> = checkpoint_store::seam::WS_RESTORE_CRASH_POINTS.to_vec();
    declared.sort_unstable();
    assert_eq!(executed, declared);
}

/// A crash before the rename, then the target taken by someone else: the
/// rerun refuses (nothing is written into it) and names the staging the
/// crash left; the unfinished restore can still go elsewhere with --to.
#[test]
fn a_rerun_after_a_crash_respects_a_target_taken_meanwhile() {
    let w = plain_world("rcrash-taken");
    let out = w.sb.ckpt_crash(
        "ws-restore:staged-recorded-unplaced",
        &["ws", "restore", w.name, "--yes"],
    );
    assert_ne!(out.code, 0);
    write(&w.tree, "mine.txt", "not yours\n");
    let again = w.sb.ckpt(&["ws", "restore", w.name, "--yes"]);
    assert_eq!(again.code, 1, "{}{}", again.stdout, again.stderr);
    assert_eq!(support::refused_code(&again), "ws/restore-target-exists");
    assert_eq!(names(&w.tree), ["mine.txt"]);
    // A plan names the staging the crash left, with its command.
    let plan = w.sb.ckpt(&["ws", "restore", w.name, "--dry-run", "--json"]);
    let doc = json(&plan);
    assert_eq!(get(&doc, &["leftovers"]).as_array().unwrap().len(), 1);
    let elsewhere = w.sb.ws_dir().join("alpha-back");
    let out = w.sb.ckpt(&[
        "ws",
        "restore",
        w.name,
        "--to",
        elsewhere.to_str().unwrap(),
        "--yes",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(project_snapshot(&elsewhere, &[]), w.expected);
    assert_eq!(record_state(&w.sb, &w.id), "ready");
    assert_eq!(
        names(&w.tree),
        ["mine.txt"],
        "the other directory is untouched"
    );
}

/// Review round 8, Q1: a restore stopped in its attach
/// (`ws-restore:git-registered-unmoved`). The owner, wanting git back, makes
/// the restored files a worktree by hand (ckpt's own printed re-attach
/// steps; detached, because the stopped run's scratch registration holds
/// the branch), commits on that detached HEAD and stages more work. The
/// rerun refuses `ws/restore-git-unfinished` with "drop it with these":
/// `rm -- <tree>/.git` and `rm -rf -- <admin>`. Followed, the owner's
/// commit is reachable from nothing (HEAD lived in that admin directory)
/// and the staged state is gone.
#[test]
fn review_r8_restore_drop_advice_deletes_an_owners_worktree() {
    if !git_available() {
        return;
    }
    let w = git_world("rv8-owner-wt");
    let out = w.sb.ckpt_crash(
        "ws-restore:renamed-unrecorded",
        &["ws", "restore", w.name, "--yes"],
    );
    assert_ne!(out.code, 0);
    let main = w.main.clone().unwrap();
    let head = git(&main, &["rev-parse", "feature"]).trim().to_string();
    let s = w.sb.ws_dir().join("by-hand");
    let t = w.tree.to_str().unwrap().to_string();
    git(
        &main,
        &[
            "worktree",
            "add",
            "--detach",
            "--no-checkout",
            s.to_str().unwrap(),
            &head,
        ],
    );
    fs::rename(s.join(".git"), w.tree.join(".git")).unwrap();
    fs::remove_dir(&s).unwrap();
    git(&main, &["worktree", "repair", &t]);
    git(&w.tree, &["read-tree", "HEAD"]);
    write(&w.tree, "mine.txt", "the owner's commit\n");
    git(&w.tree, &["add", "mine.txt"]);
    git(&w.tree, &["commit", "-q", "-m", "mine"]);
    let mine = git(&w.tree, &["rev-parse", "HEAD"]).trim().to_string();
    write(&w.tree, "staged.txt", "staged only\n");
    git(&w.tree, &["add", "staged.txt"]);

    let out = w.sb.ckpt(&["ws", "restore", w.name, "--yes"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    eprintln!("restore exit {}: {said}", out.code);
    // The tree's `.git` is the owner's registration now: not this
    // restore's (the two-way link is gone). The rerun refuses with no
    // command; `--abandon` lets go: the owner's worktree, commit and index
    // stay, and so do the files.
    assert_eq!(out.code, 1, "{said}");
    assert!(
        said.contains("ws/restore-not-ours") && said.contains("--abandon"),
        "{said}"
    );
    assert!(
        !said.contains("By hand") && !said.contains(support::REMOVES_A_FOLDER),
        "{said}"
    );
    let ab = w.sb.ckpt(&["ws", "restore", w.name, "--abandon"]);
    assert_eq!(ab.code, 0, "{}{}", ab.stdout, ab.stderr);
    assert_ne!(record_state(&w.sb, &w.id), "restoring");
    assert_eq!(git(&w.tree, &["rev-parse", "HEAD"]).trim(), mine, "{said}");
    assert!(git(&w.tree, &["diff", "--cached", "--name-only"]).contains("staged.txt"));
    let list = git(&main, &["worktree", "list", "--porcelain"]);
    assert!(
        !list.lines().any(|l| l.starts_with("locked ckpt ")),
        "ckpt's lock went: {list}"
    );
    let refs = git(&main, &["for-each-ref", "--contains", &mine]);
    let heads = git(&main, &["worktree", "list", "--porcelain"]);
    assert!(
        !refs.trim().is_empty() || heads.contains(&mine),
        "the owner's commit {mine} is reachable from nothing (refs: {refs:?}; worktrees: {heads})"
    );
}

/// Review round 8, Q5: `finish` records `git: attached` with `let _ =
/// self.record_op()` and then removes the operation's lock whatever that
/// write did. Simulated here: the kill at
/// `ws-restore:git-attached-record-unfinished`, with the record's `git:
/// attached` taken back out as a failed write leaves it. The owner stages
/// work in the (fully attached) worktree meanwhile. The rerun calls the
/// restore's OWN registration "an older ckpt's attempt" and prints `rm --
/// <tree>/.git` and `rm -rf -- <admin>`, which drop the staged work.
#[test]
fn review_r8_restore_unlocks_before_its_attach_is_recorded() {
    if !git_available() {
        return;
    }
    let w = git_world("rv8-unrecorded");
    let out = w.sb.ckpt_crash(
        "ws-restore:placed-recorded",
        &["ws", "restore", w.name, "--yes"],
    );
    assert_ne!(out.code, 0);
    write(&w.tree, "staged.txt", "staged work\n");
    git(&w.tree, &["add", "staged.txt"]);
    let out = w.sb.ckpt(&["ws", "restore", w.name, "--yes"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    eprintln!("rerun exit {}: {said}", out.code);
    assert!(
        !said.contains(support::REMOVES_A_FOLDER) || !said.contains("worktrees/wt1"),
        "the restore's own attached registration is offered for deletion: {said}"
    );
    // Its lock stayed on until the ready record: the rerun proves it and
    // finishes attached, the staged work kept.
    assert_eq!(out.code, 0, "{said}");
    assert_eq!(record_state(&w.sb, &w.id), "ready");
    assert!(git(&w.tree, &["diff", "--cached", "--name-only"]).contains("staged.txt"));
    let main = w.main.clone().unwrap();
    let list = git(&main, &["worktree", "list", "--porcelain"]);
    assert!(
        !list
            .lines()
            .any(|l| l.starts_with("locked") || l.starts_with("prunable")),
        "{list}"
    );
}

/// Review round 8, Q7: a restore killed right after its rename
/// (`ws-restore:placed-record-unfinished`, phase not yet `attaching`); the
/// owner makes the files a worktree by hand and commits on its detached
/// HEAD. The rerun plans afresh, meets the owner's registration at the
/// target and finishes files-only, printing ckpt's re-attach commands,
/// whose `mv <scratch>/.git <tree>/.git` replaces the owner's `.git` and
/// whose `read-tree HEAD` gives the tree a fresh index: followed, the tree
/// is no longer the owner's worktree (its commit is out of sight).
#[test]
fn review_r8_restore_reattach_advice_replaces_an_owners_git() {
    if !git_available() {
        return;
    }
    let w = git_world("rv8-reattach");
    let out = w.sb.ckpt_crash(
        "ws-restore:renamed-unrecorded",
        &["ws", "restore", w.name, "--yes"],
    );
    assert_ne!(out.code, 0);
    let main = w.main.clone().unwrap();
    let head = git(&main, &["rev-parse", "feature"]).trim().to_string();
    let s = w.sb.ws_dir().join("by-hand");
    let t = w.tree.to_str().unwrap().to_string();
    git(
        &main,
        &[
            "worktree",
            "add",
            "--detach",
            "--no-checkout",
            s.to_str().unwrap(),
            &head,
        ],
    );
    fs::rename(s.join(".git"), w.tree.join(".git")).unwrap();
    fs::remove_dir(&s).unwrap();
    git(&main, &["worktree", "repair", &t]);
    git(&w.tree, &["read-tree", "HEAD"]);
    write(&w.tree, "mine.txt", "the owner's commit\n");
    git(&w.tree, &["add", "mine.txt"]);
    git(&w.tree, &["commit", "-q", "-m", "mine"]);
    let mine = git(&w.tree, &["rev-parse", "HEAD"]).trim().to_string();
    let out = w.sb.ckpt(&["ws", "restore", w.name, "--yes", "--json"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    eprintln!("rerun exit {}: {said}", out.code);
    // Not this restore's: refused, with no command at all (no re-attach
    // advice exists any more); `--abandon` keeps the owner's worktree.
    assert_eq!(out.code, 1, "{said}");
    assert!(said.contains("ws/restore-not-ours"), "{said}");
    assert!(
        !said.contains("worktree") || !said.contains("mv "),
        "{said}"
    );
    let ab = w.sb.ckpt(&["ws", "restore", w.name, "--abandon"]);
    assert_eq!(ab.code, 0, "{}{}", ab.stdout, ab.stderr);
    assert!(w.tree.join("mine.txt").exists());
    assert_eq!(git(&w.tree, &["rev-parse", "HEAD"]).trim(), mine);
    let list = git(&main, &["worktree", "list", "--porcelain"]);
    assert!(
        !list.lines().any(|l| l.starts_with("locked ckpt ")),
        "{list}"
    );
}

/// R9: a SUCCESSFUL `ws restore --to <dir>/.ckpt-mine/wt1` (attached) ends
/// with release_git naming, as "ckpt did not run these; run them if you
/// want them", `rm -f -- <tree>/.git && rmdir ...` for the restored
/// worktree's own registration: `scratch_drop` takes any parent named
/// `.ckpt-*` for ckpt's scratch. Followed, the ready workspace loses its
/// `.git`. (On Windows a folder named `.ckpt-*` is refused as a target.)
#[cfg(target_os = "linux")]
#[test]
fn review_r9_successful_restore_names_rm_of_its_own_dotgit_under_a_dot_ckpt_parent() {
    if !git_available() {
        return;
    }
    let w = git_world("rv9-restore-dot-ckpt");
    let root = w.sb.ws_dir().join(".ckpt-mine");
    fs::create_dir_all(&root).unwrap();
    let to = root.join("wt1");
    let out = w.sb.ckpt(&[
        "ws",
        "restore",
        w.name,
        "--to",
        to.to_str().unwrap(),
        "--yes",
    ]);
    let said = format!("{}{}", out.stdout, out.stderr);
    eprintln!("restore exit {}: {said}", out.code);
    assert_eq!(out.code, 0, "{said}");
    assert!(to.join(".git").is_file(), "attached: {said}");
    assert!(
        !said.contains(&format!("rm -f -- '{}/.git'", to.display())),
        "a successful restore names the removal of its own worktree's .git: {said}"
    );
    assert!(
        !said.contains("rm -f") && !said.contains("rmdir") && !said.contains("worktree remove"),
        "{said}"
    );
    let main = w.main.clone().unwrap();
    let list = git(&main, &["worktree", "list", "--porcelain"]);
    assert!(!list.lines().any(|l| l.starts_with("locked")), "{list}");
}

/// R9: the restore stopped after its attach (`ws-restore:git-attached-
/// record-unfinished`: the registration made under `ckpt <nonce>`, the lock
/// kept until ready); the owner then deleted the restored tree. The rerun
/// refuses (the identity changed), `--abandon` is then allowed and puts the
/// record back to `reclaimed` WITHOUT release_git: the run's lock stays on a
/// registration no record names, for ever (`Registry::list` clears only
/// ready records' locks through their tree's `.git`), and the next restore
/// to that path is told to `--abandon` an unfinished run that is not there.
#[test]
fn review_r9_restore_abandon_after_attach_leaks_the_runs_lock() {
    if !git_available() {
        return;
    }
    let w = git_world("rv9-restore-abandon-lock");
    let out = w.sb.ckpt_crash(
        "ws-restore:placed-recorded",
        &["ws", "restore", w.name, "--yes"],
    );
    assert_ne!(out.code, 0, "{}{}", out.stdout, out.stderr);
    fs::remove_dir_all(&w.tree).unwrap();
    let ab = w.sb.ckpt(&["ws", "restore", w.name, "--abandon"]);
    eprintln!("abandon exit {}: {}{}", ab.code, ab.stdout, ab.stderr);
    let main = w.main.clone().unwrap();
    let list = git(&main, &["worktree", "list", "--porcelain"]);
    eprintln!("{list}");
    let next = w.sb.ckpt(&["ws", "restore", w.name, "--yes"]);
    eprintln!(
        "next restore exit {}: {}{}",
        next.code, next.stdout, next.stderr
    );
    assert!(
        !list.lines().any(|l| l.starts_with("locked ckpt ")),
        "the abandoned restore left its lock on a registration no record names:\n{list}"
    );
    assert_eq!(ab.code, 0, "{}{}", ab.stdout, ab.stderr);
    assert_ne!(record_state(&w.sb, &w.id), "restoring");
}

/// R3.3: git maps an object it cannot read to the same "missing" as an
/// absent one, so a restore never takes "missing" for an answer: with the
/// repository's pack index unreadable, the restore refuses
/// (`ws/restore-git-unanswered`) and changes nothing; the owner's explicit
/// `--files-only` restores the files without asking git anything.
#[test]
fn a_commit_git_reports_missing_is_unknown_and_files_only_is_the_owners_choice() {
    if !git_available() {
        return;
    }
    let w = git_world("rcrash-files-only");
    let main = w.main.clone().unwrap();
    git(&main, &["repack", "-adq"]);
    let pack = main.join(".git/objects/pack");
    let idx: Vec<_> = fs::read_dir(&pack)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "idx"))
        .collect();
    let closed: Option<Vec<_>> = idx.iter().map(|p| ws_sandbox::unreadable(p)).collect();
    let Some(closed) = closed else {
        return; // root reads anything
    };
    let out = w.sb.ckpt(&["ws", "restore", w.name, "--yes"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    drop(closed);
    assert_eq!(out.code, 1, "{said}");
    assert!(said.contains("ws/restore-git-unanswered"), "{said}");
    assert!(said.contains("--files-only"), "{said}");
    assert!(!w.tree.exists(), "nothing was placed");
    assert_eq!(record_state(&w.sb, &w.id), "reclaimed");
    let out =
        w.sb.ckpt(&["ws", "restore", w.name, "--files-only", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["git", "kind"]), "files_only", "{doc:?}");
    assert!(!w.tree.join(".git").exists());
    assert_eq!(project_snapshot(&w.tree, &[]), w.expected);
    let list = git(&main, &["worktree", "list", "--porcelain"]);
    assert!(!list.contains("locked"), "{list}");
}
