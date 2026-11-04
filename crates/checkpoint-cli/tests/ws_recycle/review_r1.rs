//! Review round 1 regressions.

use super::*;

// ---------------------------------------------------------------------
// Review round 1 (adversarial) reproductions.
// ---------------------------------------------------------------------

/// R1-A: recycling into the SAME commit the tree is at skips the switch-time
/// look at the index (`switch_git` asks only when `old_head != commit`), so a
/// change staged after the plan's look (here one that lives only in the
/// index, as `git apply --cached` or `git update-index` make) is dropped
/// when the index is replaced. H150 says it is "asked again right before
/// HEAD moves and the index is replaced".
#[test]
fn review_r1_same_commit_staged_after_the_look_is_lost() {
    if !sudo_ok("review_r1_same_commit_staged_after_the_look_is_lost") {
        return;
    }
    let (w, c1, _c2) = world("rv1-same-staged");
    let ws = agent_day(&w, "agent-1", &c1);
    let side = w.base.join("side.txt");
    fs::write(&side, "staged only, nowhere in the worktree\n").unwrap();
    let mut blob = String::new();
    let out = paused_recycle(&w, &c1, || {
        blob = w
            .git(&ws, &["hash-object", "-w", side.to_str().unwrap()])
            .trim()
            .to_string();
        w.git(
            &ws,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{blob},staged-only.txt"),
            ],
        );
        assert_eq!(
            w.git(&ws, &["diff", "--cached", "--name-only"]).trim(),
            "staged-only.txt"
        );
    });
    eprintln!("exit {}: {}{}", out.code, out.stdout, out.stderr);
    let staged = w.git(&ws, &["ls-files", "--", "staged-only.txt"]);
    assert_eq!(
        out.code_word(),
        "ws/recycle-staged",
        "the staged change was not looked at again; index now lists {staged:?} (exit {})",
        out.code
    );
}

/// R1-B: a commit made on a detached HEAD after the plan looked moves HEAD,
/// and `switch_git` skips every last look (staged, detached-unheld,
/// in-progress) whenever HEAD is not the planned one, so HEAD is pointed
/// at the new branch and that commit is held by nothing but the reflog.
#[test]
fn review_r1_detached_commit_after_the_look_is_stranded() {
    if !sudo_ok("review_r1_detached_commit_after_the_look_is_stranded") {
        return;
    }
    let (w, c1, c2) = world("rv1-detached");
    ok(
        &w,
        &[
            "ws",
            "new",
            "agent-1",
            "--rev",
            &c1,
            "--detach",
            "--no-sync",
        ],
    );
    let ws = w.ws("agent-1");
    write(&ws, "notes/HANDOFF.md", "what I was doing\n");
    let out = ck(&w, &["ws", "release", "agent-1"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let mut made = String::new();
    let out = paused_recycle(&w, &c2, || {
        w.git(
            &ws,
            &["commit", "-q", "--allow-empty", "-m", "made after the look"],
        );
        made = w.git(&ws, &["rev-parse", "HEAD"]).trim().to_string();
    });
    eprintln!("exit {}: {}{}", out.code, out.stdout, out.stderr);
    let holders = w.git(
        &w.proj(),
        &["for-each-ref", "--contains", &made, "--format=%(refname)"],
    );
    let head_now = w.git(&ws, &["rev-parse", "HEAD"]).trim().to_string();
    assert!(
        out.code_word() == "ws/detached-commits" || !holders.trim().is_empty() || head_now == made,
        "commit {made} made on the detached HEAD after the look is held by no ref now \
         (HEAD is {head_now}; exit {}, {})",
        out.code,
        out.code_word()
    );
}

/// R1-C: the carried-forward roots are judged git-ignored only by the OLD
/// commit's .gitignore; a new commit whose .gitignore no longer ignores one
/// leaves `git status` showing it untracked (requirement: a clean status).
#[test]
fn review_r1_a_carried_root_the_new_commit_does_not_ignore_dirties_status() {
    if !sudo_ok("review_r1_a_carried_root_the_new_commit_does_not_ignore_dirties_status") {
        return;
    }
    let (w, c1, _c2) = world("rv1-gitignore");
    let ws = agent_day(&w, "agent-1", &c1);
    let proj = w.proj();
    w.git(&proj, &["checkout", "-q", &c1]);
    write(&proj, ".gitignore", "node_modules/\n.env\n*.local\n");
    w.git(&proj, &["add", "-A"]);
    w.git(
        &proj,
        &["commit", "-q", "-m", "c3: target/ no longer git-ignored"],
    );
    let c3 = head(&w, "HEAD");
    let out = ck(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            &c3,
        ],
    );
    eprintln!("exit {}: {}{}", out.code, out.stdout, out.stderr);
    if out.code == 0 {
        let status = w.git(&ws, &["status", "--porcelain"]);
        assert_eq!(status, "", "git status after the recycle is not clean");
    }
}
