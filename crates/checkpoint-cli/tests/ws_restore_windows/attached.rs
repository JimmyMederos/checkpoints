//! The branch and the registration come back as they were, or the restore says
//! what is in the way. (The cases that Windows has in common run from
//! `ws_restore.rs`.)

use std::time::{Duration, Instant};

use super::ws_sandbox::{fake_git, path_with, FakeGit};
use super::*;

/// What Git says of the tree, without the line that names the branch's remote.
fn status(tree: &Path) -> String {
    git(tree, &["status", "--porcelain"])
}

/// Git may change line ends as it writes a file. Nothing here goes through Git:
/// every byte is the checkpoint's, and the status is the one it was.
///
/// `core.autocrlf` is set before `ws new` checks the tree out, so the tree's
/// bytes are what Git writes under it. Set afterwards, the tree would hold
/// what the machine's own setting wrote (ckpt runs Git with the system
/// configuration, where Git for Windows sets `autocrlf=true`, and this test's
/// `git` without it): CRLF files whose blobs are LF, which `autocrlf=false`
/// calls modified. The status before the reclaim hides that only while Git
/// trusts the index's stat data (files written a tick before the index), and
/// the restored index, read from the commit, has none, so the two statuses
/// differed on a slow runner.
#[test]
fn line_ends_are_as_they_were() {
    for auto in ["true", "input", "false"] {
        let w = World::configured("attached-crlf", &[("core.autocrlf", auto)]);
        let project = w.sb.project();
        write(&w.tree, "src/crlf.txt", "one\r\ntwo\r\n");
        write(&w.tree, "src/mixed.txt", "one\r\ntwo\n");
        git(&w.tree, &["add", "src/crlf.txt"]);
        git(&w.tree, &["commit", "-q", "-m", "crlf"]);
        git(&w.tree, &["push", "-q", "origin", "HEAD"]);
        let before = status(&w.tree);
        let gone = reclaimed(w);
        gone.comes_back();
        assert_eq!(status(&gone.w.tree), before, "{auto}");
        let branch = git(&gone.w.tree, &["branch", "--show-current"]);
        assert!(!branch.trim().is_empty(), "{auto}");
        let registered = git(&project, &["worktree", "list", "--porcelain"]);
        assert!(!registered.contains("locked"), "{registered}");
    }
}

/// Somebody registers a worktree at the same path, or takes the branch, after
/// the plan: theirs stays, and the restore ends.
#[test]
fn a_registration_that_somebody_makes_meanwhile() {
    for theirs in ["path", "branch"] {
        let w = World::new("attached-meanwhile");
        let branch = git(&w.tree, &["branch", "--show-current"]);
        let branch = branch.trim().to_string();
        let gone = reclaimed(w);
        let project = gone.sb().project();
        let at = match theirs {
            "path" => gone.w.tree.clone(),
            _ => gone.sb().ws_dir().join("theirs"),
        };
        let out = gone.paused(&[], STAGED, || {
            let at = at.to_str().unwrap();
            let args: &[&str] = match theirs {
                "path" => &["worktree", "add", "-q", "--detach", at],
                _ => &["worktree", "add", "-q", at, &branch],
            };
            git(&project, args);
            write(Path::new(at), "mine.txt", "the owner's\n");
        });
        let (code, message) = refusal(&out);
        let expected = match theirs {
            "path" => "ws/restore-target-appeared",
            _ => "ws/restore-branch-in-use",
        };
        assert_eq!(code, expected, "{message}");
        assert_eq!(
            std::fs::read_to_string(at.join("mine.txt")).unwrap(),
            "the owner's\n"
        );
        assert_eq!(status(&at), "?? mine.txt\n", "{theirs}: {message}");
        if gone.w.state() == "restoring" {
            let undo = shell::advised(&message, "--abandon");
            assert_eq!(undo.len(), 1, "{message}");
            let done = shell::pasted(&gone.sb().0, undo[0]);
            assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
        }
        assert_eq!(gone.w.state(), "reclaimed");
        assert_eq!(status(&at), "?? mine.txt\n", "{theirs}");
        git(
            &project,
            &["worktree", "remove", "--force", at.to_str().unwrap()],
        );
        let out = gone.restore(&["--yes"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert_eq!(text(&json(&out), &["git", "kind"]), "attached");
        assert_eq!(work_in(&gone.w.tree), gone.work);
    }
}

/// The project was moved, or its repository is gone: the files come back, and
/// what cannot is said.
#[test]
fn the_repository_is_gone() {
    let gone = linked("attached-no-repo");
    let project = gone.sb().project();
    std::fs::rename(project.join(".git"), project.join("git-away")).unwrap();
    let out = gone.restore(&["--dry-run"]);
    assert_eq!(out.code, 0, "{}", out.stdout);
    let plan = json(&out);
    assert_eq!(text(&plan, &["git", "kind"]), "files_only", "{plan:?}");
    let out = gone.restore(&["--files-only", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&json(&out), &["git", "kind"]), "files_only");
    assert_eq!(work_in(&gone.w.tree), gone.work);
    assert!(!gone.w.tree.join(".git").exists());
}

/// A Git that never answers ends neither the plan nor the run in a hang, and
/// changes nothing.
#[test]
fn a_git_that_does_not_answer() {
    let gone = linked("attached-hangs");
    let bin = fake_git(gone.sb(), FakeGit::Hangs);
    let path = path_with(&bin);
    let env = [
        ("PATH", path.to_str().unwrap()),
        ("CKPT_GIT_TIMEOUT_SECS", "2"),
    ];
    for flag in ["--dry-run", "--yes"] {
        let started = Instant::now();
        let args = ["ws", "restore", "alpha", "--json", flag];
        let out = gone.sb().ckpt_env(&env, &args);
        let took = started.elapsed();
        assert_ne!(out.code, 0, "{}", out.stdout);
        // One question is enough to stop.
        assert!(took < Duration::from_secs(30), "{flag}: {took:?}");
        gone.still_gone();
    }
    gone.comes_back();
}

/// Git compares the path in its registration letter by letter: the tree is
/// registered at the path as the disk spells it.
#[test]
fn a_target_in_other_letter_case_is_registered_as_it_is() {
    let gone = linked("attached-case");
    let parent = gone.sb().ws_dir().join("Other Folder");
    std::fs::create_dir(&parent).unwrap();
    let at = parent.join("Beta");
    let given = gone.sb().ws_dir().join("OTHER folder").join("Beta");
    let out = gone.restore(&["--to", given.to_str().unwrap(), "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    gone.is_back_at(&at);
    let trees = git(&gone.sb().project(), &["worktree", "list", "--porcelain"]);
    let spelled = at.to_str().unwrap().replace('\\', "/");
    assert!(trees.contains(&format!("worktree {spelled}\n")), "{trees}");
}
