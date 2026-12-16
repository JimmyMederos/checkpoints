//! Review round 6: what proves a tree or a registration is the run's own
//! (HAZARDS H155), and advice that drops only what it names (H156).

use super::*;

/// R6: the round-5 W2 fix (adopt only the worktree carrying this run's lock)
/// covered the slow path only. The FAST path's resume wrote ckpt's marker
/// into any tree at the target that git has registered ("had lost its
/// marker"), so an owner's hand-made worktree, with untracked work in it,
/// made at the target after a run stopped before placement, was marked and
/// adopted as this workspace. Now only a registration carrying this run's
/// lock is taken: `--continue` refuses and touches nothing.
#[test]
fn review_r6_fast_resume_adopts_a_hand_made_worktree() {
    let w = World::new("rv6-fast-adopt");
    kill(&w, "ws-new:staged-private", &[]);
    let record = creating(&w).remove(0);
    let target = std::path::PathBuf::from(text(&record, &["path"]));
    assert!(!target.exists());
    w.git(
        &w.proj(),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "agent",
            target.to_str().unwrap(),
            "HEAD",
        ],
    );
    write(&target, "notes/mine.md", "the owner's own work\n");
    let before = snapshot(&target);
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    eprintln!("exit {}: {said}", out.code);
    assert!(
        !target.join(".checkpoint-workspace").exists(),
        "the owner's hand-made worktree was marked as ckpt's own (exit {}): {said}",
        out.code
    );
    assert_eq!(out.code, 1, "{said}");
    assert_eq!(out.code_word(), "ws/new-not-ours", "{said}");
    // Not this run's: only `--abandon` is named (round 8), no move-away.
    assert!(
        said.contains("--abandon") && !said.contains("worktree move"),
        "{said}"
    );
    assert_eq!(snapshot(&target), before, "nothing in it was touched");
    assert_eq!(creating(&w).len(), 1, "the record stays for --abandon");
}

/// R6: same state, `--abandon` first. It refused ("ws/new-abandon-placed")
/// and said to `--continue` and then `ckpt ws reclaim agent --yes`: followed,
/// that adopts the owner's worktree and then reclaims (deletes) it. Now the
/// tree is not provably this run's, so `--abandon` lets go of the run: the
/// record goes, the worktree, its branch and every file stay as they are,
/// and nothing says to reclaim it or to `--continue`.
#[test]
fn review_r6_fast_abandon_advises_reclaiming_a_hand_made_worktree() {
    let w = World::new("rv6-fast-abandon");
    kill(&w, "ws-new:staged-private", &[]);
    let record = creating(&w).remove(0);
    let target = std::path::PathBuf::from(text(&record, &["path"]));
    w.git(
        &w.proj(),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "agent",
            target.to_str().unwrap(),
            "HEAD",
        ],
    );
    write(&target, "notes/mine.md", "the owner's own work\n");
    write(&target, ".env", "SECRET=1\n");
    write(&target, ".gitignore", ".env\n");
    let before = snapshot(&target);
    let tip = w.git(&w.proj(), &["rev-parse", "refs/heads/agent"]);
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    eprintln!("abandon exit {}: {said}", out.code);
    assert_eq!(out.code, 0, "{said}");
    assert!(
        !said.contains("reclaim") && !said.contains("--continue"),
        "the advice offers to reclaim or finish a tree this run cannot prove is its own: {said}"
    );
    assert!(
        said.contains(target.to_str().unwrap()),
        "names the tree: {said}"
    );
    assert!(said.contains("is kept"), "{said}");
    assert_eq!(snapshot(&target), before, "every file kept as it was");
    assert!(!target.join(".checkpoint-workspace").exists());
    assert_eq!(w.git(&w.proj(), &["rev-parse", "refs/heads/agent"]), tip);
    assert_eq!(
        w.git(&target, &["status", "--porcelain"]).lines().count(),
        2
    );
    assert!(creating(&w).is_empty(), "the run is let go of");
    assert!(w.records().is_empty());
    // Nothing of the run is left beside the tree.
    assert_eq!(
        w.ws_root_names(),
        [target.file_name().unwrap().to_str().unwrap()]
    );
}

/// R6 (W1 bypass): `checked_out_elsewhere` compared canonicalised paths, and
/// a path that does not exist canonicalises to None on both sides. With the
/// target absent (run stopped before placement), a worktree that has the
/// branch checked out but whose directory is not there right now (moved
/// with a plain `mv`, or on an unmounted disk) counted as "here", and
/// `--abandon` offered `update-ref -d` for its branch. Now that worktree is
/// elsewhere: the branch is named as checked out there and never offered.
#[test]
fn review_r6_update_ref_d_offered_for_a_branch_checked_out_in_a_moved_worktree() {
    let w = World::new("rv6-upd-moved");
    kill(&w, "ws-new:staged-private", &[]);
    let theirs = w.base.join("theirs");
    w.git(
        &w.proj(),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "agent",
            theirs.to_str().unwrap(),
            "HEAD",
        ],
    );
    write(&theirs, "wip.txt", "uncommitted work\n");
    let moved = w.base.join("theirs-moved");
    std::fs::rename(&theirs, &moved).unwrap();
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    eprintln!("exit {}: {said}", out.code);
    assert_eq!(out.code, 0, "{said}");
    assert!(
        !said.contains("update-ref -d"),
        "offered the deletion of a branch checked out in {}: {said}",
        theirs.display()
    );
    // Since the atomic registration no branch advice is printed at all.
    std::fs::rename(&moved, &theirs).unwrap();
    let head = w.git_out(&theirs, &["rev-parse", "--verify", "HEAD"]);
    assert_eq!(head.code, 0, "{} is still on its branch", theirs.display());
}

/// R6: a fast run stopped after git attached the tree, before the record
/// became ready (`ws-new:placed-recorded`). The owner works in
/// the tree and commits (it is a normal worktree on branch `agent`). The
/// round-5 post-repair check refused `--continue` forever, with a message
/// that contradicted itself, and `--abandon` refused too ("finish it with
/// --continue"). Now `--continue` refuses saying what moved and that
/// `--abandon` is the way out, and `--abandon` lets go of the run: the tree,
/// the branch and the commit stay.
#[test]
fn review_r6_fast_commit_after_attach_is_stuck_both_ways() {
    let w = World::new("rv6-stuck");
    kill(&w, "ws-new:placed-recorded", &[]);
    let ws = w.ws("agent");
    write(&ws, "work.txt", "committed work\n");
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
    let tip = w.git(&w.proj(), &["rev-parse", "refs/heads/agent"]);
    let cont = w.ckpt(&["ws", "new", "agent", "--continue"]);
    let said = format!("{}{}", cont.stdout, cont.stderr);
    eprintln!("continue exit {}: {said}", cont.code);
    assert_eq!(cont.code, 1, "{said}");
    assert!(
        !said.contains("is not the registration this run made"),
        "{said}"
    );
    assert!(said.contains("HEAD moved"), "says what moved: {said}");
    assert!(said.contains("--abandon"), "names the way out: {said}");
    let ab = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    let said = format!("{}{}", ab.stdout, ab.stderr);
    eprintln!("abandon exit {}: {said}", ab.code);
    assert_eq!(ab.code, 0, "--abandon gets out: {said}");
    assert!(!said.contains("reclaim"), "{said}");
    assert!(ws.join("work.txt").exists());
    assert_eq!(w.git(&w.proj(), &["rev-parse", "refs/heads/agent"]), tip);
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
    assert!(w.records().is_empty(), "the run is let go of");
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    assert!(
        list.contains(&format!(
            "worktree {}",
            ws.display()
                .to_string()
                .replace(std::path::MAIN_SEPARATOR, "/")
        )),
        "{list}"
    );
    assert!(!list.contains("locked"), "{list}");
}

/// R6 (wording fix 5, `git worktree move`): a slow-path run stopped once
/// its tree was placed (since the hardening the add checks out in a private
/// scratch, so this is the first point the owner can reach it; the worktree
/// still carries the run's lock); the owner commits in it, so the resume does not adopt it and
/// says to move it away with `git worktree move`. git refuses to move a
/// locked worktree, so the printed advice failed. Now it unlocks first.
#[test]
fn review_r6_worktree_move_advice_fails_on_the_runs_own_lock() {
    let w = World::new("rv6-move-locked");
    write(&w.proj(), ".gitattributes", "*.txt eol=crlf\n");
    write(&w.proj(), "lines.txt", "a\nb\n");
    w.git(&w.proj(), &["add", "-A"]);
    w.git(&w.proj(), &["commit", "-q", "-m", "crlf"]);
    kill(&w, "ws-new:renamed-unrecorded", &[]);
    let ws = w.ws("agent");
    write(&ws, "work.txt", "committed work\n");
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
    eprintln!("exit {}: {said}", out.code);
    assert_eq!(out.code_word(), "ws/new-not-ours", "{said}");
    // Since round 8 no move-away advice is printed at all (no by-path
    // unlock either): the tree is not this run's (its HEAD moved), so only
    // `--abandon` is named, and it removes the run's lock, after which git
    // moves the worktree like any other.
    assert!(
        !said.contains("worktree move") && !said.contains("worktree unlock"),
        "{said}"
    );
    assert!(said.contains("--abandon"), "{said}");
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let elsewhere = w.base.join("moved-away");
    let moved = w.git_out(
        &w.proj(),
        &[
            "worktree",
            "move",
            ws.to_str().unwrap(),
            elsewhere.to_str().unwrap(),
        ],
    );
    assert_eq!(moved.code, 0, "{}{}", moved.stdout, moved.stderr);
    assert!(elsewhere.join("work.txt").exists());
}
