//! The project folder was renamed, with its store and repository, while a
//! workspace was released or a recycle had stopped. Git's links between the
//! two lead to the old place then, until `git worktree repair`.

use super::*;

const NEXT: &[&str] = &["ws", "new", "agent-2", "--sudo-scan", "--recycle-from"];

fn moved(w: &World) -> std::path::PathBuf {
    let to = w.base.join("proj-moved");
    fs::rename(w.proj(), &to).unwrap();
    to
}

#[test]
fn a_moved_project_recycles_once_git_knows_its_worktrees_again() {
    if !sudo_ok("a_moved_project_recycles_once_git_knows_its_worktrees_again") {
        return;
    }
    let (w, _, c2) = setup("recycle-moved");
    let tree = w.ws("agent-1");
    let before = snapshot(&tree);
    let proj = moved(&w);
    let args = [NEXT, &["agent-1", "--rev", &c2]].concat();
    let out = w.ckpt_in(&proj, &args);
    assert_eq!(out.code_word(), "ws/recycle-not-linked", "{}", out.stderr);
    assert!(snapshot(&tree) == before);
    w.git(&proj, &["worktree", "repair"]);
    let out = w.ckpt_in(&proj, &args);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    fs::rename(&proj, w.proj()).unwrap();
    w.git(&w.proj(), &["worktree", "repair"]);
    assert_eq!(w.ws("agent-2"), tree);
    assert_exact(&w, &tree, &c2, "moved");
    assert_rescued(&w, "moved");
}

/// What stood in the tree does, but for ckpt's marker and its staging folder.
fn nothing_went(before: &[(String, Entry)], tree: &Path, at: &str) {
    let left = snapshot(tree);
    for entry in before {
        let path = &entry.0;
        let own = path.starts_with(".ckpt-recycle-") || path == ".checkpoint-workspace";
        assert!(own || left.contains(entry), "{at}: {path}");
    }
}

/// It does not go on from the new place, it loses nothing there, and it can be
/// let go of there; back in the old place it finishes.
#[test]
fn a_recycle_that_stopped_before_the_project_moved_loses_nothing() {
    if !sudo_ok("a_recycle_that_stopped_before_the_project_moved_loses_nothing") {
        return;
    }
    let go_on = ["ws", "new", "agent-2", "--continue", "--sudo-scan"];
    let let_go = ["ws", "new", "agent-2", "--abandon"];
    for seam in [
        "ws-recycle:intent-recorded",
        "ws-recycle:mid-clear",
        "ws-recycle:mid-place",
        "ws-recycle:switched-unmarked",
    ] {
        for repaired in [false, true] {
            for end in ["back", "abandon"] {
                let at = format!("{seam}, repaired {repaired}, {end}");
                let (w, _, c2) = setup("recycle-moved-stopped");
                let tree = w.ws("agent-1");
                let whole = snapshot(&tree);
                kill(&w, seam, &c2);
                let before = snapshot(&tree);
                let proj = moved(&w);
                if repaired {
                    w.git(&proj, &["worktree", "repair"]);
                }
                let out = w.ckpt_in(&proj, &go_on);
                assert_ne!(out.code, 0, "{at}: {}", out.stdout);
                // Before the clearing the refusal also undoes the run. After
                // it, what was staged can be placed without Git.
                let undone = seam == "ws-recycle:intent-recorded";
                if undone {
                    assert!(snapshot(&tree) == whole, "{at}: {}", out.stderr);
                } else {
                    nothing_went(&before, &tree, &at);
                }
                if end == "abandon" && !undone {
                    let out = w.ckpt_in(&proj, &let_go);
                    assert_eq!(out.code, 0, "{at}: {}{}", out.stdout, out.stderr);
                    nothing_went(&before, &tree, &at);
                }
                fs::rename(&proj, w.proj()).unwrap();
                w.git(&w.proj(), &["worktree", "repair"]);
                if undone {
                    assert_eq!(state_of(&w, "agent-1"), "ready", "{at}");
                    continue;
                }
                if end == "back" {
                    let out = ck(&w, &go_on);
                    assert_eq!(out.code, 0, "{at}: {}{}", out.stdout, out.stderr);
                    assert_exact(&w, &tree, &c2, &at);
                }
                assert_eq!(state_of(&w, "agent-1"), "recycled", "{at}");
                assert_rescued(&w, &at);
            }
        }
    }
}
