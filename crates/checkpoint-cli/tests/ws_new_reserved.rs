//! `ckpt ws new` refuses a commit that tracks a name ckpt itself writes at
//! the root of every new tree (split from ws_new.rs for the file-size
//! ratchet).

#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_new_support.rs"]
mod support;

use std::fs;

use support::{write, World};

/// A commit that tracks a name ckpt writes at the root of a new tree (the
/// marker, or the gitfile's temporary `.git.ckpt-new`) is refused while
/// planning, on both paths, before anything is recorded: the project's
/// tracked file is untouched and the name stays free. On this
/// case-sensitive filesystem another spelling of the marker is a different
/// file, so it is kept as it is (Tiwaz review of PR #15).
#[test]
fn a_commit_tracking_a_name_ckpt_writes_is_refused_on_both_paths() {
    for (tag, name, slow) in [
        ("gitfile-temp-fast", ".git.ckpt-new", false),
        ("gitfile-temp-slow", ".git.ckpt-new", true),
        ("marker-slow", ".checkpoint-workspace", true),
    ] {
        let w = World::new(tag);
        write(&w.proj(), name, "tracked\n");
        w.git(&w.proj(), &["add", "-A"]);
        w.git(&w.proj(), &["commit", "-q", "-m", "reserved name"]);
        if slow {
            w.git(&w.proj(), &["config", "core.autocrlf", "true"]);
        }
        let out = w.ckpt(&["ws", "new", "agent-1", "--json"]);
        assert_eq!(out.code, 1, "{tag}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stdout.contains("ws/new-marker-tracked"),
            "{tag}: {}{}",
            out.stdout,
            out.stderr
        );
        assert_eq!(
            fs::read_to_string(w.proj().join(name)).unwrap(),
            "tracked\n",
            "{tag}"
        );
        assert_eq!(w.git(&w.proj(), &["status", "--porcelain"]), "", "{tag}");
        // Nothing was recorded: the name is free once the commit is fixed.
        let list = w.ckpt(&["ws", "list", "--json"]);
        assert!(!list.stdout.contains("agent-1"), "{tag}: {}", list.stdout);
        w.git(&w.proj(), &["rm", "-q", name]);
        w.git(&w.proj(), &["commit", "-q", "-m", "fixed"]);
        w.new_ws(&["agent-1"]);
    }
    // Case-sensitive here: `.CHECKPOINT-WORKSPACE` is another file.
    let w = World::new("marker-case");
    write(&w.proj(), ".CHECKPOINT-WORKSPACE", "tracked\n");
    w.git(&w.proj(), &["add", "-A"]);
    w.git(&w.proj(), &["commit", "-q", "-m", "upper"]);
    w.new_ws(&["agent-1"]);
    let ws = w.ws("agent-1");
    assert_eq!(
        fs::read_to_string(ws.join(".CHECKPOINT-WORKSPACE")).unwrap(),
        "tracked\n"
    );
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
}

/// The check reads the commit's root, not the directory git runs in: a
/// project that is a subdirectory of its repository is neither refused for
/// a reserved name inside that subdirectory nor let through when the name
/// is at the root (`git ls-tree --full-tree`).
#[test]
fn the_check_reads_the_commit_root_for_a_project_in_a_subdirectory() {
    let w = World::new("reserved-subdir");
    let app = w.proj().join("app");
    write(&app, "a.txt", "a\n");
    write(&app, ".git.ckpt-new", "not at the root\n");
    w.git(&w.proj(), &["add", "-A"]);
    w.git(&w.proj(), &["commit", "-q", "-m", "app"]);
    let init = w.ckpt_in(&app, &["init"]);
    assert_eq!(init.code, 0, "{}{}", init.stdout, init.stderr);
    let out = w.ckpt_in(&app, &["ws", "new", "sub-1", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);

    write(&w.proj(), ".git.ckpt-new", "at the root\n");
    w.git(&w.proj(), &["add", "-A"]);
    w.git(&w.proj(), &["commit", "-q", "-m", "root"]);
    let out = w.ckpt_in(&app, &["ws", "new", "sub-2", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("ws/new-marker-tracked"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_eq!(
        std::fs::read_to_string(w.proj().join(".git.ckpt-new")).unwrap(),
        "at the root\n"
    );
}

/// A recycle keeps the released tree's registration and writes no gitfile,
/// so the reserved-name check (for a new tree) does not apply to it: a
/// recycle into a commit tracking `.git.ckpt-new` is planned as on main.
/// Only the absence of this refusal is asserted; the holder scan may still
/// answer cannot-tell on a busy machine.
#[test]
fn a_recycle_is_not_refused_for_a_reserved_name() {
    let w = World::new("reserved-recycle");
    w.new_ws(&["old"]);
    let out = w.ckpt(&["ws", "release", "old"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    write(&w.proj(), ".git.ckpt-new", "tracked\n");
    w.git(&w.proj(), &["add", "-A"]);
    w.git(&w.proj(), &["commit", "-q", "-m", "reserved"]);
    let out = w.ckpt(&[
        "ws",
        "new",
        "new",
        "--recycle-from",
        "old",
        "--dry-run",
        "--json",
    ]);
    assert!(
        !out.stdout.contains("ws/new-marker-tracked") && !out.stderr.contains("new-marker-tracked"),
        "{}{}",
        out.stdout,
        out.stderr
    );
}
