//! Review round 9 reproductions.

use super::*;

fn slow_world_r9(tag: &str) -> World {
    let w = World::new(tag);
    write(&w.proj(), ".gitattributes", "*.txt eol=crlf\n");
    write(&w.proj(), "lines.txt", "a\nb\n");
    w.git(&w.proj(), &["add", "-A"]);
    w.git(&w.proj(), &["commit", "-q", "-m", "crlf"]);
    w
}

/// R9: the slow path stopped after its `git worktree add` (the worktree is
/// registered under the run's lock), and the owner deleted the half-made
/// tree. The slow `--continue` does not ask the one rule when the target is
/// absent: it runs `git worktree add` again, git refuses ("missing but
/// locked"), and the run DISCARDS its record. The run's `ckpt <nonce>` lock
/// is left on a registration no record names: `--abandon` has nothing to
/// abandon, and the next `ws new` at that path is told to `--abandon` it.
#[test]
fn review_r9_slow_continue_after_the_tree_went_leaks_the_runs_lock() {
    let w = slow_world_r9("rv9-slow-gone");
    kill(&w, "ws-new:placed-recorded", &[]);
    let ws = w.ws("agent");
    std::fs::remove_dir_all(&ws).unwrap();
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    eprintln!("continue exit {} {}: {said}", out.code, out.code_word());
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    eprintln!("worktrees after --continue:\n{list}");
    let records = creating(&w).len();
    let locked = list.lines().any(|l| l.starts_with("locked ckpt "));
    let ab = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    eprintln!(
        "abandon exit {} {}: {}{}",
        ab.code,
        ab.code_word(),
        ab.stdout,
        ab.stderr
    );
    let again = w.ckpt(&["ws", "new", "agent", "--path", ws.to_str().unwrap()]);
    eprintln!(
        "fresh ws new at the path: exit {} {}: {}{}",
        again.code,
        again.code_word(),
        again.stdout,
        again.stderr
    );
    assert!(
        records == 1 || !locked,
        "--continue dropped the record ({said}) and left ckpt's lock on the run's registration \
         with no record to --abandon:\n{list}"
    );
    // The one rule refused (the run's registration is not at a tree it can
    // finish) and named only `--abandon`, which released it.
    assert_ne!(out.code, 0, "{said}");
    assert!(said.contains("--abandon"), "{said}");
    assert_eq!(records, 1, "the record is kept while the lock is on");
    assert_eq!(ab.code, 0, "{}{}", ab.stdout, ab.stderr);
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    assert!(
        !list.lines().any(|l| l.starts_with("locked ckpt ")),
        "{list}"
    );
    assert!(w
        .records()
        .iter()
        .all(|r| text(r, &["state"]) != "creating"));
}

/// R9: `ckpt ws list` (every verb) now reads `<tree>/.git` of every ready
/// workspace (`clear_ready_lock`) with a plain `read_to_string`, with no
/// check that it is a regular file. A `.git` that is a FIFO hangs every
/// ckpt command of the store.
#[cfg(unix)]
#[test]
fn review_r9_list_hangs_on_a_dotgit_that_is_a_fifo() {
    let w = World::new("rv9-fifo");
    let out = w.ckpt(&["ws", "new", "agent"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let ws = w.ws("agent");
    std::fs::remove_file(ws.join(".git")).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(ws.join(".git"))
        .status()
        .unwrap();
    assert!(made.success());
    // Panics (killed) when it hangs.
    let out = w.ckpt_within(&[], &["ws", "list"], std::time::Duration::from_secs(20));
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    // A dry run does not hang either (it panics when it does).
    let _ = w.ckpt_within(
        &[],
        &["ws", "reclaim", "agent", "--dry-run"],
        std::time::Duration::from_secs(20),
    );
}

/// R9: `scratch_drop` decides "ckpt's own scratch" by the parent's name
/// alone (`.ckpt-*`). For a workspace made with `--path` under a directory
/// whose name starts with `.ckpt-` (a hidden workspaces root), the release
/// names, for the run's OWN registration at the target, `rm -f --
/// <target>/.git && rmdir -- <target> <parent>`: followed, it deletes the
/// worktree's `.git` (the `rmdir` then fails on the files), leaving the
/// owner's commits' worktree registration prunable and the tree outside git.
#[test]
fn review_r9_release_names_rm_of_a_worktrees_dotgit_under_a_dot_ckpt_parent() {
    let w = World::new("rv9-dot-ckpt");
    // No workspace goes under such a folder on Windows.
    let root = w
        .base
        .join(if cfg!(windows) { "mine" } else { ".ckpt-mine" });
    std::fs::create_dir_all(&root).unwrap();
    let ws = root.join("agent");
    kill(
        &w,
        "ws-new:placed-recorded",
        &["--path", ws.to_str().unwrap()],
    );
    assert!(ws.join(".git").is_file());
    // The owner works in it: the one rule now says "not this run's".
    write(&ws, "work.txt", "committed work\n");
    w.git(&ws, &["add", "work.txt"]);
    w.git(&ws, &["commit", "-q", "-m", "owner work"]);
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    assert_ne!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let ab = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    let told = format!("{}{}", ab.stdout, ab.stderr);
    eprintln!("abandon exit {} {}: {told}", ab.code, ab.code_word());
    assert_eq!(ab.code, 0, "{told}");
    let dotgit = format!("{}/.git", ws.display());
    assert!(
        !told.contains(&format!("rm -f -- '{dotgit}'")),
        "the release names the removal of the worktree's own .git: {told}"
    );
    assert!(
        !told.contains("rm -f") && !told.contains("rmdir") && !told.contains("worktree remove"),
        "{told}"
    );
    assert!(ws.join(".git").is_file(), "its .git is kept");
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    assert!(
        !list.lines().any(|l| l.starts_with("locked ckpt ")),
        "{list}"
    );
}
