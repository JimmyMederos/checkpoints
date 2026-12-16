//! The implementation review of the atomic registration (`ws restore`):
//! each test is a reviewer's reproduction or source scenario, ported
//! (findings 2, 3 and 6; docs/HAZARDS.md H155, H164, H167).
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

#[path = "cli/ws_restore_support.rs"]
mod support;

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;

use support::ckpt_command;
#[cfg(unix)]
use support::record_state;
use ws_sandbox::{get, git, git_available, json, repo, text, with_origin, write, Out, Sandbox};

fn said(out: &Out) -> String {
    format!("{}{}", out.stdout, out.stderr)
}

/// A linked worktree `wt1` on branch `feature`, reclaimed.
fn linked(tag: &str) -> (Sandbox, PathBuf, PathBuf, String) {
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
    write(&tree, "owner.txt", "the owner's edit\n");
    let id = sb.adopt(&tree);
    let out = sb.ckpt(&["ws", "reclaim", "wt1", "--yes"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    (sb, main, tree, id)
}

fn restore_op(sb: &Sandbox, id: &str) -> checkpoint_format::JsonValue {
    get(&sb.record(id), &["restore"]).clone()
}

fn staging_of(sb: &Sandbox, id: &str) -> PathBuf {
    let op = restore_op(sb, id);
    PathBuf::from(
        get(&op, &["staging"])
            .as_array()
            .and_then(|a| a.last())
            .and_then(|v| v.as_str())
            .expect("a staging container"),
    )
}

fn run_with(sb: &Sandbox, env: &[(&str, String)], args: &[&str]) -> Out {
    let mut command = ckpt_command(sb, args);
    for (k, v) in env {
        command.env(k, v);
    }
    let output = command.output().expect("spawn ckpt");
    Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// Finding 6 (reproduced twice): `--files-only` on a restore that already
/// published its registration refuses with the way through, instead of
/// silently attaching; abandon, then `--files-only`, restores plain files.
#[test]
fn files_only_on_a_restore_in_flight_refuses_with_the_way_through() {
    if !git_available() {
        return;
    }
    let (sb, _main, tree, id) = linked("files-only-in-flight");
    let out = sb.ckpt_crash("ws-restore:published", &["ws", "restore", "wt1", "--yes"]);
    assert!(out.stdout.contains("CRASH-POINT"), "{}", said(&out));
    let before = sb.record(&id);
    let out = sb.ckpt(&["ws", "restore", "wt1", "--files-only", "--yes"]);
    assert_eq!(out.code, 1, "{}", said(&out));
    assert!(
        said(&out).contains("ws/restore-files-only-in-flight"),
        "{}",
        said(&out)
    );
    assert!(said(&out).contains("--abandon"), "{}", said(&out));
    assert_eq!(sb.record(&id), before, "nothing changed");
    assert!(!tree.join(".git").exists());
    let out = sb.ckpt(&["ws", "restore", "wt1", "--abandon"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    let out = sb.ckpt(&["ws", "restore", "wt1", "--files-only", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    assert_eq!(text(&json(&out), &["git", "kind"]), "files_only");
    assert!(!tree.join(".git").exists());
    assert_eq!(
        fs::read_to_string(tree.join("owner.txt")).unwrap(),
        "the owner's edit\n"
    );
}

/// Finding 2 (reproduced three times): the rerun of a restore stopped
/// after publication, whose branch question git does not answer (the git
/// that asked is killed after answering, before ckpt reads the answer),
/// stops with everything kept: the record `restoring`, the published
/// registration untouched (same inode). Claim no longer rolls the phase
/// back to `intent`, so the decider sees the unanswered fact.
#[cfg(unix)]
#[test]
fn an_unanswered_branch_question_after_publication_keeps_everything() {
    if !git_available() {
        return;
    }
    let (sb, main, _tree, id) = linked("branch-killed");
    let out = sb.ckpt_crash("ws-restore:published", &["ws", "restore", "wt1", "--yes"]);
    assert!(out.stdout.contains("CRASH-POINT"), "{}", said(&out));
    let op = restore_op(&sb, &id);
    assert_eq!(text(&op, &["phase"]), "registering");
    let wid = text(&op, &["register", "wid"]).to_string();
    let admin = main.join(".git/worktrees").join(&wid);
    let inode = fs::metadata(&admin).unwrap().ino();
    let before = restore_op(&sb, &id);
    // A git that runs the real query, then is killed before answering.
    let bin = sb.0.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let real = String::from_utf8(
        std::process::Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let log = sb.0.join("answered.log");
    let script = bin.join("git");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\ncase \" $* \" in *\" for-each-ref \"*\"refs/heads/feature\"*) \
             \"{real}\" \"$@\" >> \"{log}\" 2>&1; kill -9 $$ ;; *) exec \"{real}\" \"$@\" ;; \
             esac\n",
            real = real.trim(),
            log = log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let out = run_with(&sb, &[("PATH", path)], &["ws", "restore", "wt1", "--yes"]);
    assert!(
        fs::read_to_string(&log).is_ok_and(|t| t.contains("refs/heads/feature")),
        "the real query answered"
    );
    assert_eq!(out.code, 1, "{}", said(&out));
    assert!(
        said(&out).contains("ws/restore-git-unanswered"),
        "{}",
        said(&out)
    );
    assert_eq!(record_state(&sb, &id), "restoring");
    assert_eq!(restore_op(&sb, &id), before, "the operation is unchanged");
    assert_eq!(fs::metadata(&admin).unwrap().ino(), inode, "A is untouched");
    // With git answering again the restore finishes.
    let out = sb.ckpt(&["ws", "restore", "wt1", "--yes"]);
    assert_eq!(out.code, 0, "{}", said(&out));
}

/// Finding 3: a plain restore's tree, placed and recorded placed (the
/// sentinel and the container gone), moved back into its container made
/// again, then abandoned: the container keeps the sentinel, and no later
/// restore offers to remove it.
#[test]
fn an_abandoned_plain_restore_keeps_a_once_public_tree_unremovable() {
    // The folder they make, as a umask of 022, 002 or 000 has it.
    for mode in [0o755, 0o775, 0o777] {
        once_public_and_moved_back(mode);
        if cfg!(windows) {
            break;
        }
    }
}

fn once_public_and_moved_back(mode: u32) {
    let sb = Sandbox::new("plain-moved-back");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    let out = sb.ckpt_crash(
        "ws-restore:staging-cleared",
        &["ws", "restore", "alpha", "--yes"],
    );
    assert!(out.stdout.contains("CRASH-POINT"), "{}", said(&out));
    assert_eq!(text(&restore_op(&sb, &id), &["phase"]), "placed");
    let staging = staging_of(&sb, &id);
    assert!(!staging.exists(), "cleanup removed it");
    fs::create_dir(&staging).unwrap();
    #[cfg(unix)]
    ws_sandbox::set_mode(&staging, mode);
    #[cfg(not(unix))]
    let _ = mode;
    write(&tree, "owner-after.txt", "written after the placement\n");
    fs::rename(&tree, staging.join("tree")).unwrap();
    let out = sb.ckpt(&["ws", "restore", "alpha", "--abandon"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    // On Windows the folder they made is not ckpt's: nothing is written in it.
    let marked = staging.join("placing").is_file();
    assert_eq!(marked, cfg!(unix), "the history stays in S");
    let out = sb.ckpt(&["ws", "restore", "alpha", "--yes"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    let text = said(&out);
    assert!(!text.contains(support::REMOVES_A_FOLDER), "{text}");
    assert!(staging.join("tree/owner-after.txt").is_file());
}
