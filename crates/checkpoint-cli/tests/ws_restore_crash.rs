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
    // Git is back; the record is not ready yet.
    ("ws-restore:git-attached-record-unfinished", true, true),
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
            kill_and_recover(&world, seam, *placed);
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

/// Review round 7, finding 7: the same state left by a ckpt that did not
/// lock its registration (removed by hand here). Nothing proves the
/// registration is this restore's, so it is not taken up and the restore
/// does not finish around it (that would leave a prunable admin): it stays
/// `restoring` with the commands that drop it; followed, the next run
/// registers the tree afresh.
#[test]
fn a_restore_never_takes_up_a_registration_without_its_lock() {
    if !git_available() {
        return;
    }
    let w = git_world("rcrash-unlocked");
    let (main, admin) = repair_not_run(&w);
    fs::remove_file(admin.join("locked")).unwrap();
    let out = w.sb.ckpt(&["ws", "restore", w.name, "--yes"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert_eq!(out.code, 1, "{said}");
    assert_eq!(
        support::refused_code(&out),
        "ws/restore-git-unfinished",
        "{said}"
    );
    assert_eq!(record_state(&w.sb, &w.id), "restoring");
    assert_eq!(
        project_snapshot(&w.tree, &[]),
        w.expected,
        "the tree is kept"
    );
    let at = said.find("By hand: `").expect("the commands") + "By hand: `".len();
    let commands: Vec<String> = said[at..]
        .trim_end()
        .trim_end_matches('`')
        .split("`; `")
        .map(str::to_string)
        .collect();
    for command in &commands {
        let ran = std::process::Command::new("sh")
            .args(["-c", command.split('`').next().unwrap()])
            .output()
            .unwrap();
        assert!(
            ran.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&ran.stderr)
        );
    }
    let again = w.sb.ckpt(&["ws", "restore", w.name, "--yes", "--json"]);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(text(&json(&again), &["git", "kind"]), "attached");
    let list = git(&main, &["worktree", "list", "--porcelain"]);
    assert!(
        !list
            .lines()
            .any(|l| l.starts_with("prunable") || l.starts_with("locked")),
        "{list}"
    );
    assert_eq!(porcelain(&w.tree), w.status);
}
