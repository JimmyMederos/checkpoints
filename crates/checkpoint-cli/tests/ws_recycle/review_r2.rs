//! Review round 2 regressions.

use super::*;

// ---------------------------------------------------------------------
// Review round 2 (adversarial) reproductions.
// ---------------------------------------------------------------------

/// R2-A: `.ckptignore` matches by path, git's `dir/` pattern only matches a
/// directory. A carried root that is a SYMLINK to a directory passes the
/// plan's scratch check (which makes a real directory there) though the new
/// commit's `node_modules/` does not ignore a link: the run clears and
/// places, then the verification's `ls-files --others` refuses. A refusal
/// must come before anything changed.
#[cfg(unix)] // A junction: `ws_recycle_windows.rs`.
#[test]
fn review_r2_a_symlinked_root_is_refused_only_after_the_clearing() {
    if !sudo_ok("review_r2_a_symlinked_root_is_refused_only_after_the_clearing") {
        return;
    }
    let (w, c1, _c2) = world("rv2-symroot");
    let proj = w.proj();
    w.git(&proj, &["checkout", "-q", &c1]);
    // cA ignores node_modules by a pattern that also matches a link.
    write(
        &proj,
        ".gitignore",
        "target/\nnode_modules\n.env\n*.local\n",
    );
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "cA"]);
    let ca = head(&w, "HEAD");
    // cB: the directory-only form (and a source change).
    write(
        &proj,
        ".gitignore",
        "target/\nnode_modules/\n.env\n*.local\n",
    );
    write(&proj, "src/main.rs", "fn main() { println!(\"cB\"); }\n");
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "cB"]);
    let cb = head(&w, "HEAD");
    let ws = agent_day(&w, "agent-1", &ca);
    let shared = w.base.join("shared-node-modules");
    fs::create_dir_all(&shared).unwrap();
    fs::write(shared.join("index.js"), "module.exports = 2;\n").unwrap();
    fs::remove_dir_all(ws.join("node_modules")).unwrap();
    std::os::unix::fs::symlink(&shared, ws.join("node_modules")).unwrap();
    assert_eq!(
        w.git(&ws, &["status", "--porcelain", "--", "node_modules"]),
        "",
        "cA ignores the link"
    );
    let before = snapshot(&ws);
    let records = w.records().len();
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
            &cb,
        ],
    );
    eprintln!("exit {}: {}{}", out.code, out.stdout, out.stderr);
    if out.code == 0 {
        assert_eq!(w.git(&ws, &["status", "--porcelain"]), "", "status dirty");
    } else {
        eprintln!("old record now {:?}", record_by_name(&w, "agent-1"));
        assert_untouched(&w, &ws, &before, records);
    }
}

/// Stop a recycle right after it moved HEAD, before the index is written.
/// (Ported from review round 2, which held `index.lock` to stop it there;
/// since round 3 a lock is refused before the clearing, so a crash seam
/// stops it instead.) Returns the admin dir.
fn stopped_after_head_moved(w: &World, ws: &Path, c2: &str) -> PathBuf {
    let admin = PathBuf::from(
        w.git(ws, &["rev-parse", "--absolute-git-dir"])
            .trim()
            .to_string(),
    );
    let out = w.ckpt_crash(
        "ws-recycle:head-moved-index-unwritten",
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            c2,
        ],
    );
    assert!(
        out.stdout.contains("CRASH-POINT"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_eq!(
        w.git(ws, &["symbolic-ref", "HEAD"]).trim(),
        "refs/heads/agent-2",
        "HEAD was moved before the index was written"
    );
    admin
}

/// R2-B: once HEAD is on the new branch, `switch_git` skips the whole last
/// look (staged, in progress) because "this run moved HEAD". A change
/// staged between the stopped run and `--continue` (the index is still
/// the old one) is then dropped when the index is replaced.
#[test]
fn review_r2_staged_after_head_moved_is_dropped_by_continue() {
    if !sudo_ok("review_r2_staged_after_head_moved_is_dropped_by_continue") {
        return;
    }
    let (w, c1, c2) = world("rv2-staged-moved");
    let ws = agent_day(&w, "agent-1", &c1);
    stopped_after_head_moved(&w, &ws, &c2);
    let side = w.base.join("side.txt");
    fs::write(&side, "staged only, nowhere in the worktree\n").unwrap();
    let blob = w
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
    let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    eprintln!("continue: exit {}: {}{}", out.code, out.stdout, out.stderr);
    let listed = w.git(&ws, &["ls-files", "--", "staged-only.txt"]);
    assert!(
        out.code != 0 || !listed.trim().is_empty(),
        "--continue finished and the staged-only change is gone from the index"
    );
}

/// R2-C: after a stopped switch, work committed on the new branch (HEAD is
/// on it) makes `--continue` refuse; `--abandon` then says "the recycle
/// made branch agent-2 ... and left it" and prints `git branch -D agent-2`
/// (and `worktree remove --force`), which would delete that work.
#[test]
fn review_r2_abandon_advises_force_deleting_a_branch_holding_new_work() {
    if !sudo_ok("review_r2_abandon_advises_force_deleting_a_branch_holding_new_work") {
        return;
    }
    let (w, c1, c2) = world("rv2-abandon-advice");
    let ws = agent_day(&w, "agent-1", &c1);
    stopped_after_head_moved(&w, &ws, &c2);
    // The agent repairs git by hand and commits real work on the branch.
    w.git(&ws, &["reset", "-q"]);
    write(&ws, "work.txt", "work committed after the stop\n");
    w.git(&ws, &["add", "work.txt"]);
    w.git(&ws, &["commit", "-q", "-m", "work"]);
    let work = w.git(&ws, &["rev-parse", "HEAD"]).trim().to_string();
    let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    eprintln!("continue: exit {}: {}{}", out.code, out.stdout, out.stderr);
    assert_ne!(out.code, 0);
    let out = ck(&w, &["ws", "new", "agent-2", "--abandon", "--json"]);
    eprintln!("abandon: exit {}: {}{}", out.code, out.stdout, out.stderr);
    assert_eq!(out.code, 0);
    let holders = w.git(
        &w.proj(),
        &["for-each-ref", "--contains", &work, "--format=%(refname)"],
    );
    assert_eq!(
        holders.trim(),
        "refs/heads/agent-2",
        "only the branch holds it"
    );
    assert!(
        !out.stdout.contains("branch -D"),
        "abandon advises force-deleting agent-2, which alone holds commit {work}"
    );
}

/// Review round 2, finding 3: a carried root that is a regular file (not a
/// directory) is refused before anything changes.
#[test]
fn a_carried_root_that_is_a_file_is_refused_first() {
    if !sudo_ok("a_carried_root_that_is_a_file_is_refused_first") {
        return;
    }
    let (w, c1, c2) = world("root-file");
    let ws = agent_day(&w, "agent-1", &c1);
    fs::remove_dir_all(ws.join("node_modules")).unwrap();
    fs::write(ws.join("node_modules"), "not a directory\n").unwrap();
    let before = snapshot(&ws);
    let records = w.records().len();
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
            &c2,
        ],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    // `node_modules/` does not git-ignore a file, so the reclaim plan's own
    // refusal (an untracked file under an ignored path) may come first.
    assert!(
        ["ws/recycle-root-not-directory", "ws/untracked-ignored"]
            .contains(&out.code_word().as_str()),
        "{}",
        out.code_word()
    );
    assert_untouched(&w, &ws, &before, records);
}

/// Review round 2, finding 3: the tree's own `core.excludesFile` counts when
/// the plan asks whether the new commit ignores a carried root.
#[test]
fn the_trees_own_excludes_file_counts() {
    if !sudo_ok("the_trees_own_excludes_file_counts") {
        return;
    }
    let (w, c1, _) = world("excludes-file");
    let proj = w.proj();
    // c3 no longer ignores target/ in .gitignore; a repository-level
    // excludes file does.
    write(&proj, ".gitignore", "node_modules/\n.env\n*.local\n");
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "c3"]);
    let c3 = head(&w, "HEAD");
    let excludes = w.base.join("repo-excludes");
    fs::write(&excludes, "target/\n").unwrap();
    w.git(
        &proj,
        &["config", "core.excludesFile", excludes.to_str().unwrap()],
    );
    let ws = agent_day(&w, "agent-1", &c1);
    let doc = ok(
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
    assert_eq!(text(&doc, &["action"]), "recycled");
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
}

/// Review round 2, finding 7a: a kept file hard-linked outside the tree is
/// written again, so it is a file of its own, as git's checkout makes it.
#[test]
fn a_hard_linked_kept_file_is_written_again() {
    if !sudo_ok("a_hard_linked_kept_file_is_written_again") {
        return;
    }
    let (w, c1, c2) = world("hard-link");
    let ws = agent_day(&w, "agent-1", &c1);
    let outside = w.base.join("outside-link");
    fs::hard_link(ws.join("keep/k12.txt"), &outside).unwrap();
    ok(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            &c2,
        ],
    );
    assert_eq!(names_of(&ws.join("keep/k12.txt")), 1);
    assert_eq!(fs::read_to_string(&outside).unwrap(), "kept 12\n");
    assert_exact(&w, &ws, &c2);
}

/// Review round 2, finding 7b: a worktree registered with relative paths
/// (`worktree.useRelativePaths`) is recognised whatever the working
/// directory.
#[test]
fn a_worktree_with_relative_paths_is_recognised() {
    if !sudo_ok("a_worktree_with_relative_paths_is_recognised") {
        return;
    }
    let (w, c1, c2) = world("relative-gitdir");
    let ws = agent_day(&w, "agent-1", &c1);
    let repaired = w.git_out(
        &w.proj(),
        &[
            "-c",
            "worktree.useRelativePaths=true",
            "worktree",
            "repair",
            ws.to_str().unwrap(),
        ],
    );
    let dotgit = fs::read_to_string(ws.join(".git")).unwrap();
    if repaired.code != 0 || dotgit.contains(&*w.base.to_string_lossy()) {
        eprintln!("SKIPPED: this git does not write relative worktree paths ({dotgit})");
        return;
    }
    let doc = ok(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            &c2,
        ],
    );
    assert_eq!(text(&doc, &["action"]), "recycled");
    assert_exact(&w, &ws, &c2);
}
