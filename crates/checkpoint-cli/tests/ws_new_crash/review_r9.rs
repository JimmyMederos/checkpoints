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
    kill(&w, "ws-new:attached-record-unfinished", &[]);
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

/// R9: the fast run stopped after its `.git` moved into the tree and before
/// `git worktree repair` (its registration still names the scratch, which
/// is gone); the owner committed and staged work in the tree, so the one
/// rule says "not ours" and `--abandon` releases. When `repair` fails in
/// that release, release_git says it "left it as it is", then names the
/// guarded `worktree remove` of the SCRATCH path, computed from the
/// registration's stale `gitdir`: the very registration the tree's `.git`
/// uses. Followed, it drops the owner's worktree registration (index and
/// HEAD).
#[test]
fn review_r9_abandon_names_removal_of_the_trees_own_registration() {
    let w = World::new("rv9-repair-fails");
    kill(&w, "ws-restore:git-registered-unmoved", &[]);
    let ws = w.ws("agent");
    let parent = ws.parent().unwrap().to_path_buf();
    let scratch = w
        .ws_root_names()
        .into_iter()
        .find(|n| n.ends_with("-git"))
        .expect("the git scratch");
    let scratch = parent.join(scratch);
    let tree_name = ws.file_name().unwrap();
    // The stop between the move and `repair`: the .git is in the tree, the
    // scratch gone, the registration still names it.
    std::fs::rename(scratch.join(tree_name).join(".git"), ws.join(".git")).unwrap();
    std::fs::remove_dir(scratch.join(tree_name)).unwrap();
    std::fs::remove_dir(&scratch).unwrap();
    // The owner works in it: a commit, and a staged file.
    write(&ws, "work.txt", "committed work\n");
    w.git(&ws, &["add", "work.txt"]);
    w.git(&ws, &["commit", "-q", "-m", "owner work"]);
    write(&ws, "staged.txt", "staged only\n");
    w.git(&ws, &["add", "staged.txt"]);
    let admin = std::fs::read_to_string(ws.join(".git")).unwrap();
    let admin = std::path::PathBuf::from(admin.trim().strip_prefix("gitdir:").unwrap().trim());
    // `repair` cannot write the registration's gitdir.
    std::fs::set_permissions(admin.join("gitdir"), std::fs::Permissions::from_mode(0o444)).unwrap();
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    eprintln!("continue exit {} {}: {said}", out.code, out.code_word());
    assert_ne!(out.code, 0, "{said}");
    let ab = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    let told = format!("{}{}", ab.stdout, ab.stderr);
    eprintln!("abandon exit {} {}: {told}", ab.code, ab.code_word());
    assert_eq!(ab.code, 0, "{told}");
    // No command at all is printed for a registration (review round 9).
    assert!(
        !told.contains("`[ ! -e ") && !told.contains("worktree remove") && !told.contains("rm -f"),
        "{told}"
    );
    assert!(admin.is_dir(), "the registration is kept");
    assert_eq!(w.git_out(&ws, &["status", "--porcelain"]).code, 0);
    let Some(at) = told.find("`[ ! -e ") else {
        return;
    };
    let command = told[at + 1..].split('`').next().unwrap().to_string();
    eprintln!("following: {command}");
    let ran = std::process::Command::new("sh")
        .args(["-c", &command])
        .output()
        .unwrap();
    eprintln!(
        "ran: {} {}",
        ran.status,
        String::from_utf8_lossy(&ran.stderr)
    );
    let status = w.git_out(&ws, &["status", "--porcelain"]);
    assert!(
        admin.is_dir() && status.code == 0,
        "following the printed `{command}` dropped the registration {} the owner's tree \
         uses (git status: {} {}{})",
        admin.display(),
        status.code,
        status.stdout,
        status.stderr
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
    let root = w.base.join(".ckpt-mine");
    std::fs::create_dir_all(&root).unwrap();
    let ws = root.join("agent");
    kill(
        &w,
        "ws-new:attached-record-unfinished",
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
