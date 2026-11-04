//! Review round 8 reproductions.

use super::*;

/// `--continue` refused naming only `--abandon`; `--abandon` then lets go:
/// the record and the run's lock go, every file stays.
fn refused_then_released(w: &World, said: &str, keep: &str) {
    assert!(said.contains("--abandon"), "{said}");
    assert!(
        !said.contains("--continue again")
            && !said.contains("reclaim")
            && !said.contains("worktree move"),
        "{said}"
    );
    let ws = w.ws("agent");
    let ab = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    let told = format!("{}{}", ab.stdout, ab.stderr);
    assert_eq!(ab.code, 0, "{told}");
    assert!(!told.contains("reclaim"), "{told}");
    assert!(w.records().is_empty(), "{told}");
    assert!(ws.join(keep).exists(), "{told}");
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    assert!(!list.lines().any(|l| l.starts_with("locked")), "{list}");
}

fn slow_world(tag: &str) -> World {
    let w = World::new(tag);
    write(&w.proj(), ".gitattributes", "*.txt eol=crlf\n");
    write(&w.proj(), "lines.txt", "a\nb\n");
    w.git(&w.proj(), &["add", "-A"]);
    w.git(&w.proj(), &["commit", "-q", "-m", "crlf"]);
    w
}

/// R8: the slow path stopped after its marker was written and its lock let
/// go (`ws-new:attached-record-unfinished`); the owner then committed in the
/// worktree. H155 says a registration is the run's "only at the planned ref
/// and commit", and the fast path refuses this (`finish_attached`); the slow
/// path's `--continue` finishes it as this workspace, never asking.
#[test]
fn review_r8_slow_continue_finishes_a_tree_whose_head_moved() {
    let w = slow_world("rv8-slow-moved");
    let planned = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
    kill(&w, "ws-new:attached-record-unfinished", &[]);
    let ws = w.ws("agent");
    write(&ws, "work.txt", "owner's work\n");
    w.git(&ws, &["add", "work.txt"]);
    w.git(
        &ws,
        &[
            "-c",
            "user.name=o",
            "-c",
            "user.email=o@o",
            "commit",
            "-q",
            "-m",
            "work",
        ],
    );
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    eprintln!("continue exit {} {}: {said}", out.code, out.code_word());
    assert_ne!(
        out.code, 0,
        "a tree whose HEAD moved off {planned} was finished as this workspace: {said}"
    );
    assert!(said.contains("HEAD moved"), "{said}");
    refused_then_released(&w, &said, "work.txt");
    assert_ne!(
        w.git(&ws, &["rev-parse", "HEAD"]).trim(),
        planned,
        "the commit is kept"
    );
}

/// R8: same stop, then the owner replaced the tree's `.git` with a
/// repository of its own (`rm .git && git init`). The fast path calls that
/// "nothing there is ours"; the slow path's `--continue` makes it a ready
/// workspace of the project.
#[test]
fn review_r8_slow_continue_adopts_a_tree_with_the_owners_git_init() {
    let w = slow_world("rv8-slow-init");
    kill(&w, "ws-new:attached-record-unfinished", &[]);
    let ws = w.ws("agent");
    std::fs::remove_file(ws.join(".git")).unwrap();
    w.git(&ws, &["init", "-q"]);
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    eprintln!("continue exit {} {}: {said}", out.code, out.code_word());
    assert_ne!(
        out.code, 0,
        "a tree holding the owner's own repository was finished as a worktree: {said}"
    );
    refused_then_released(&w, &said, ".git/HEAD");
    assert!(ws.join(".git").is_dir(), "the owner's repository is kept");
}

/// R8 (minor): the run stopped with its locked registration in the scratch
/// (`ws-restore:git-registered-unmoved`), and the owner removed the scratch
/// by hand. `--abandon` removes the run's lock and names the guarded removal
/// of that registration (its tree is gone), which works as printed.
#[test]
fn review_r8_abandon_names_the_scratch_registration_whose_scratch_went() {
    let w = World::new("rv8-scratch-gone");
    kill(&w, "ws-restore:git-registered-unmoved", &[]);
    let ws = w.ws("agent");
    let scratch = w
        .ws_root_names()
        .into_iter()
        .find(|n| n.ends_with("-git"))
        .expect("the git scratch");
    std::fs::remove_dir_all(ws.parent().unwrap().join(&scratch)).unwrap();
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert_eq!(out.code, 0, "{said}");
    let at = said.find("`[ ! -e ").expect("the guarded removal") + 1;
    let command = said[at..].split('`').next().unwrap().to_string();
    assert!(
        command.contains(&scratch) && command.contains("worktree remove"),
        "{command}"
    );
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    assert!(!list.lines().any(|l| l.starts_with("locked")), "{list}");
    let ran = std::process::Command::new("sh")
        .args(["-c", &command])
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "{command}: {}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    assert!(!list.contains(&scratch), "{list}");
    assert!(ws.join("README.md").is_file(), "the tree is kept");
}
