//! Real-process kill proofs for `ckpt ws restore` (docs/HAZARDS.md H140).
//!
//! Every crash seam in `checkpoint_format::seam::WS_RESTORE_CRASH_POINTS` is
//! armed in a child `ckpt` (`CHECKPOINT_ALLOW_CRASH_POINTS=1` plus
//! `CHECKPOINT_CRASH_AT=<seam>`), which aborts at that exact boundary. The
//! parent then checks what a cold reader finds: the target holds nothing,
//! or the whole verified tree, never part of one; the record says
//! `restoring`; the rescue head is unstamped (GC cannot age it out while the
//! restore is unfinished). The next `ckpt ws restore --yes` resumes or
//! finishes it, ending with the exact tree, the ready record and, for a
//! linked worktree, git registered again; a staging directory a crash left is
//! named with the command that removes it, and never removed for you.
//!
//! The executed set is asserted equal to the declared slice.
#![cfg(target_os = "linux")]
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
    assert_ne!(out.code, 0, "{seam}: the process should have aborted");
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
        notes.contains("rm -rf"),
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
    // Files written into the private staging tree, not yet verified: a
    // half-written tree exists, but only there.
    ("ws-restore:files-written-unverified", false, false),
    // Verified, marked, its identity recorded; not renamed.
    ("ws-restore:staged-recorded-unplaced", false, false),
    // Renamed into place; the record still says `staged`.
    ("ws-restore:placed-record-unfinished", false, true),
    // `git worktree add` registered the scratch; its `.git` not moved yet.
    ("ws-restore:git-registered-unmoved", true, true),
    // The index filled while the registration is still in the scratch
    // (H157), its `.git` not moved yet.
    ("ws-restore:git-indexed-unmoved", true, true),
    // The `.git` moved into the tree, `repair` not run.
    ("ws-restore:git-moved-unrepaired", true, true),
    // Git is back; the record is not ready yet.
    ("ws-restore:git-attached-record-unfinished", true, true),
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

/// The scratch registration a restore killed at
/// `ws-restore:git-registered-unmoved` left, with its `.git` moved into the
/// tree and the scratch gone, as a `repair` that never ran leaves it.
fn repair_not_run(w: &World) -> (PathBuf, PathBuf) {
    let out = w.sb.ckpt_crash(
        "ws-restore:git-registered-unmoved",
        &["ws", "restore", w.name, "--yes"],
    );
    assert_ne!(out.code, 0);
    let scratch = staging_in(&w.sb.ws_dir())
        .into_iter()
        .find(|n| n.ends_with("-git"))
        .expect("the git scratch");
    let scratch = w.sb.ws_dir().join(scratch);
    fs::rename(scratch.join("wt1/.git"), w.tree.join(".git")).unwrap();
    fs::remove_dir(scratch.join("wt1")).unwrap();
    fs::remove_dir(&scratch).unwrap();
    let main = w.main.clone().unwrap();
    let admin = main.join(".git/worktrees/wt1");
    (main, admin)
}

/// Review round 7, finding 1 (`ws restore`): from that state the restore
/// resumes by the operation's lock, runs `repair` and finishes attached: no
/// registration is left whose `gitdir` names the gone scratch (prunable: a
/// prune would lose its index and HEAD), and the lock is gone.
#[test]
fn a_restore_whose_repair_did_not_run_repairs_and_finishes() {
    if !git_available() {
        return;
    }
    let w = git_world("rcrash-unrepaired");
    let (main, admin) = repair_not_run(&w);
    assert!(fs::read_to_string(admin.join("locked"))
        .unwrap()
        .starts_with("ckpt "));
    let again = w.sb.ckpt(&["ws", "restore", w.name, "--yes", "--json"]);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    let doc = json(&again);
    assert_eq!(text(&doc, &["git", "kind"]), "attached", "{doc:?}");
    let list = git(&main, &["worktree", "list", "--porcelain"]);
    assert!(
        !list
            .lines()
            .any(|l| l.starts_with("prunable") || l.starts_with("locked")),
        "{list}"
    );
    assert_eq!(porcelain(&w.tree), w.status);
    assert_eq!(record_state(&w.sb, &w.id), "ready");
}

/// Review round 7, finding 7, under round 8's one rule: the same state left
/// by a ckpt that did not lock its registration (the lock removed by hand
/// here). Nothing proves the registration is this restore's, so it is not
/// taken up: the restore finishes as plain files, git left exactly as it is
/// (the registration and the tree's `.git` kept), and no command to remove
/// anything is printed.
#[test]
fn a_restore_never_takes_up_a_registration_without_its_lock() {
    if !git_available() {
        return;
    }
    let w = git_world("rcrash-unlocked");
    let (main, admin) = repair_not_run(&w);
    fs::remove_file(admin.join("locked")).unwrap();
    let out = w.sb.ckpt(&["ws", "restore", w.name, "--yes", "--json"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert_eq!(out.code, 0, "{said}");
    let doc = json(&out);
    assert_eq!(text(&doc, &["git", "kind"]), "files_only", "{doc:?}");
    assert!(
        !said.contains("rm -rf") && !said.contains("rm -- "),
        "{said}"
    );
    assert!(
        text(&doc, &["git", "detail"]).contains("left git as it is"),
        "{doc:?}"
    );
    assert_eq!(record_state(&w.sb, &w.id), "ready");
    assert_eq!(
        project_snapshot(&w.tree, &[]),
        w.expected,
        "the tree is kept"
    );
    assert!(admin.is_dir(), "the registration is left alone");
    assert!(w.tree.join(".git").is_file(), "its .git is left alone");
    let _ = main;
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
        "ws-restore:git-registered-unmoved",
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
    // Under the one rule the owner's worktree is not this restore's: it
    // finishes as plain files, git left alone, and no command is printed.
    assert_eq!(out.code, 0, "{said}");
    assert!(
        !said.contains("By hand") && !said.contains("rm -rf"),
        "{said}"
    );
    assert_eq!(record_state(&w.sb, &w.id), "ready");
    assert_eq!(git(&w.tree, &["rev-parse", "HEAD"]).trim(), mine, "{said}");
    assert!(git(&w.tree, &["diff", "--cached", "--name-only"]).contains("staged.txt"));
    let list = git(&main, &["worktree", "list", "--porcelain"]);
    assert!(
        !list.lines().any(|l| l.starts_with("locked")),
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
        "ws-restore:git-attached-record-unfinished",
        &["ws", "restore", w.name, "--yes"],
    );
    assert_ne!(out.code, 0);
    let file =
        w.sb.store()
            .join("workspaces")
            .join(format!("{}.json", w.id));
    let text = fs::read_to_string(&file).unwrap();
    assert!(text.contains("\"git\":\"attached\""), "{text}");
    fs::write(&file, text.replace("\"git\":\"attached\"", "\"git\":null")).unwrap();
    write(&w.tree, "staged.txt", "staged work\n");
    git(&w.tree, &["add", "staged.txt"]);
    let out = w.sb.ckpt(&["ws", "restore", w.name, "--yes"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    eprintln!("rerun exit {}: {said}", out.code);
    assert!(
        !said.contains("rm -rf -- ") || !said.contains("worktrees/wt1"),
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
        "ws-restore:placed-record-unfinished",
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
    eprintln!("rerun exit {}: {}{}", out.code, out.stdout, out.stderr);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["git", "kind"]), "files_only", "{doc:?}");
    let commands: Vec<String> = get(&doc, &["git", "commands"])
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    eprintln!("commands: {commands:#?}");
    assert!(
        commands.is_empty(),
        "no re-attach commands are printed: {commands:?}"
    );
    for command in commands.iter().filter(|c| !c.starts_with('#')) {
        let ran = std::process::Command::new("sh")
            .args(["-c", command])
            .output()
            .unwrap();
        eprintln!(
            "ran {command}: {} {}",
            ran.status,
            String::from_utf8_lossy(&ran.stderr)
        );
    }
    let list = git(&main, &["worktree", "list", "--porcelain"]);
    let reachable = git(&main, &["for-each-ref", "--contains", &mine]);
    eprintln!(
        "after: mine.txt exists {}; worktrees: {list}; refs containing {mine}: {reachable:?}",
        w.tree.join("mine.txt").exists()
    );
    assert!(
        w.tree.join("mine.txt").exists(),
        "following the printed re-attach commands deleted the owner's committed file from the tree"
    );
    assert_eq!(
        git(&w.tree, &["rev-parse", "HEAD"]).trim(),
        mine,
        "following the printed re-attach commands took the tree away from the owner's worktree"
    );
}

/// R9: a SUCCESSFUL `ws restore --to <dir>/.ckpt-mine/wt1` (attached) ends
/// with release_git naming, as "ckpt did not run these; run them if you
/// want them", `rm -f -- <tree>/.git && rmdir ...` for the restored
/// worktree's own registration: `scratch_drop` takes any parent named
/// `.ckpt-*` for ckpt's scratch. Followed, the ready workspace loses its
/// `.git`.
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
        "ws-restore:git-attached-record-unfinished",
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
