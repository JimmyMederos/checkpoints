//! Review rounds 1-3 regressions around crashes, continue and abandon.

use super::*;

// ---------------------------------------------------------------------
// Review round 1 (adversarial) reproductions.
// ---------------------------------------------------------------------

/// R1-D: `--abandon` after git was switched (the `switched-unmarked` seam)
/// leaves the branch the recycle made, with the unregistered tree's HEAD on
/// it, and the note does not name it; a fresh `ws new agent-2` then refuses
/// the branch.
#[test]
fn review_r1_abandon_after_the_switch_names_the_branch_it_made() {
    if !sudo_ok("review_r1_abandon_after_the_switch_names_the_branch_it_made") {
        return;
    }
    let (w, _c1, c2) = setup("rv1-abandon-switched");
    let ws = w.ws("agent-1");
    kill(&w, "ws-recycle:switched-unmarked", &c2);
    let out = ck(&w, &["ws", "new", "agent-2", "--abandon"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    eprintln!("abandon said: {}", out.stdout);
    let head_ref = w.git_out(&ws, &["symbolic-ref", "-q", "HEAD"]);
    eprintln!("tree HEAD now: {}", head_ref.stdout.trim());
    let again = ck(&w, &["ws", "new", "agent-2", "--rev", &c2, "--no-sync"]);
    eprintln!("fresh ws new agent-2: {} {}", again.code, again.code_word());
    assert_rescued(&w, "rv1-abandon-switched");
    assert!(
        out.stdout.contains("agent-2") && out.stdout.contains("branch"),
        "the abandon did not name the branch agent-2 it left (tree HEAD {}); fresh ws new: {}",
        head_ref.stdout.trim(),
        again.code_word()
    );
}

/// R1-E: what a crash between the guarded removal's move-aside and its
/// unlink leaves (`ckpt-aside-<pid>-<random>.tmp` holding a rescued file)
/// stops every `--continue` (H136 refusal), with a message that says to
/// "run the reclaim again". Simulated: after the `mid-clear` seam, one file
/// the clearing still had to remove is renamed to an aside name.
#[test]
fn review_r1_an_aside_left_by_a_crash_mid_unlink_blocks_continue() {
    if !sudo_ok("review_r1_an_aside_left_by_a_crash_mid_unlink_blocks_continue") {
        return;
    }
    let (w, _c1, c2) = setup("rv1-aside");
    let ws = w.ws("agent-1");
    kill(&w, "ws-recycle:mid-clear", &c2);
    let victim = [".env", "notes/HANDOFF.md", "two.txt", "keep/k03.txt"]
        .into_iter()
        .find(|p| ws.join(p).is_file())
        .expect("something left to remove");
    let aside = ws
        .join(victim)
        .with_file_name("ckpt-aside-4242-0123456789abcdef.tmp");
    fs::rename(ws.join(victim), &aside).unwrap();
    let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    eprintln!(
        "continue: {} {}\n{}{}",
        out.code,
        out.code_word(),
        out.stdout,
        out.stderr
    );
    assert_eq!(
        out.code, 0,
        "--continue cannot finish after an aside was left"
    );
}

/// Item 10: staged copies are never synced, so a resume must not trust
/// them. After a kill at each seam while files are staged, one staged file
/// is torn (cut short, with zeros at the end) and another deleted (at one
/// seam the whole staging directory goes); `--continue` writes them again
/// from the store and still makes the exact tree.
#[test]
fn torn_or_missing_staged_files_are_staged_again() {
    if !sudo_ok("torn_or_missing_staged_files_are_staged_again") {
        return;
    }
    fn staged_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let meta = fs::symlink_metadata(&path).unwrap();
                if meta.is_dir() {
                    staged_files(&path, out);
                } else if meta.is_file() {
                    out.push(path);
                }
            }
        }
    }
    for seam in [
        "ws-recycle:staged-tree-untouched",
        "ws-recycle:clearing-recorded",
        "ws-recycle:mid-clear",
        "ws-recycle:cleared-unplaced",
        "ws-recycle:mid-place",
        "ws-recycle:placed-git-unswitched",
    ] {
        let (w, _c1, c2) = setup(&format!("torn-{}", seam.trim_start_matches("ws-recycle:")));
        let ws = w.ws("agent-1");
        kill(&w, seam, &c2);
        let parent = ws.parent().unwrap().to_path_buf();
        let staging: Vec<std::path::PathBuf> = support::names(&parent)
            .into_iter()
            .filter(|n| n.starts_with(".ckpt-recycle-"))
            .map(|n| parent.join(n))
            .collect();
        let mut files = Vec::new();
        for dir in &staging {
            staged_files(dir, &mut files);
        }
        files.sort();
        if seam == "ws-recycle:cleared-unplaced" {
            for dir in &staging {
                fs::remove_dir_all(dir).unwrap();
            }
        } else {
            if let Some(first) = files.first() {
                let mut torn = fs::read(first).unwrap();
                torn.truncate(torn.len() / 2);
                torn.resize(torn.len() + 1, 0);
                fs::write(first, torn).unwrap();
            }
            if let Some(second) = files.get(1) {
                fs::remove_file(second).unwrap();
            }
        }
        let out = ck(
            &w,
            &[
                "ws",
                "new",
                "agent-2",
                "--continue",
                "--sudo-scan",
                "--json",
            ],
        );
        assert_eq!(out.code, 0, "{seam}: {}{}", out.stdout, out.stderr);
        assert_exact(&w, &ws, &c2, seam);
        assert_rescued(&w, seam);
    }
}

/// Review round 1, finding 5: a branch of the recycle's name made by
/// someone else while the run was stopped (here at the commit itself) is
/// not taken for the recycle's own: `--continue` refuses and moves nothing.
#[test]
fn a_branch_made_meanwhile_is_not_taken_for_the_recycles_own() {
    if !sudo_ok("a_branch_made_meanwhile_is_not_taken_for_the_recycles_own") {
        return;
    }
    let (w, _c1, c2) = setup("branch-meanwhile");
    let ws = w.ws("agent-1");
    kill(&w, "ws-recycle:placed-git-unswitched", &c2);
    w.git(&w.proj(), &["branch", "agent-2", &c2]);
    let head = w.git(&ws, &["symbolic-ref", "HEAD"]);
    let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-branch-taken");
    assert_eq!(w.git(&ws, &["symbolic-ref", "HEAD"]), head, "HEAD moved");
}

/// Review round 1, finding 9: a commit collected while the run was stopped
/// (it was on no branch) cannot be switched to: `--continue` refuses with
/// the way out instead of failing inside git, and `--abandon` still lets go
/// of the tree with the previous agent's work restorable.
#[test]
fn a_commit_collected_meanwhile_is_named_and_abandonable() {
    if !sudo_ok("a_commit_collected_meanwhile_is_named_and_abandonable") {
        return;
    }
    let (w, _c1, c2) = setup("collected");
    let proj = w.proj();
    w.git(&proj, &["checkout", "-q", "--detach", &c2]);
    write(&proj, "loose.txt", "on no branch\n");
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "loose"]);
    let loose = rev(&w, "HEAD");
    w.git(&proj, &["checkout", "-q", "--detach", &c2]);
    kill(&w, "ws-recycle:cleared-unplaced", &loose);
    w.git(&proj, &["reflog", "expire", "--expire=now", "--all"]);
    w.git(&proj, &["gc", "-q", "--prune=now"]);
    assert_ne!(
        w.git_out(&proj, &["cat-file", "-e", &format!("{loose}^{{commit}}")])
            .code,
        0,
        "the commit is still there"
    );
    let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-commit-gone");
    let out = ck(&w, &["ws", "new", "agent-2", "--abandon"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_rescued(&w, "collected");
}

/// R3-B: a power loss in `placing` after a rename reached the disk but
/// before the file's data did (ext4 commits its journal every few seconds,
/// and every fsync elsewhere on the volume commits it too; the delayed
/// data comes later) leaves a placed name with no bytes. `place` re-places
/// only MISSING names, so `verify` refuses it as "changed after it was
/// proven or placed" on every `--continue`: the run never finishes, and
/// the advice says to move "what you want to keep" out of the tree.
/// Simulated here: killed right after the first rename, that file then
/// emptied.
#[test]
fn review_r3_a_placed_file_torn_by_a_power_loss_never_finishes() {
    if !sudo_ok("review_r3_a_placed_file_torn_by_a_power_loss_never_finishes") {
        return;
    }
    let (w, _c1, c2) = setup("rv3-torn-placed");
    let ws = w.ws("agent-1");
    // Since round 3 a placed name only ever holds synced bytes, unless the
    // recycle ran with --no-sync: the case a power loss can tear.
    let out = w.ckpt_crash(
        "ws-recycle:mid-place",
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            &c2,
            "--no-sync",
        ],
    );
    assert!(
        out.stdout.contains("CRASH-POINT"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    // The first file placed (sources are placed in path order).
    let first = ws.join("bin/run.sh");
    let meta = fs::symlink_metadata(&first).unwrap();
    assert!(meta.is_file(), "bin/run.sh was placed first");
    fs::OpenOptions::new()
        .write(true)
        .open(&first)
        .unwrap()
        .set_len(0)
        .unwrap();
    // Round 4: wrong bytes at a placed name stop the run in both modes, the
    // file kept where it is and named; a --no-sync run adds how to let the
    // recycle write it again.
    let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert_ne!(out.code, 0, "a torn placed file must stop the run: {said}");
    assert!(said.contains("bin/run.sh"), "names the file: {said}");
    assert!(said.contains("--no-sync"), "the --no-sync hint: {said}");
    assert_eq!(
        fs::metadata(&first).unwrap().len(),
        0,
        "the file is kept as it is"
    );
    // Followed as printed: delete it, and --continue writes it again.
    fs::remove_file(&first).unwrap();
    let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_exact(&w, &ws, &c2, "torn");
}

/// Round 4, finding 1: a path of the new commit the recycle has not placed
/// yet that now holds someone's file (written into the tree while the run was
/// stopped) is never moved or overwritten: the no-replace rename meets it, the
/// run stops naming it, and the file is kept byte for byte.
#[test]
fn review_r4_an_unplaced_path_holding_someones_file_is_kept() {
    if !sudo_ok("review_r4_an_unplaced_path_holding_someones_file_is_kept") {
        return;
    }
    let (w, _c1, c2) = setup("rv4-unplaced-kept");
    let ws = w.ws("agent-1");
    kill(&w, "ws-recycle:cleared-unplaced", &c2);
    // A path only the new commit has, which nothing placed yet.
    let new_path = "gen/g05.txt".to_string();
    assert!(fs::symlink_metadata(ws.join(&new_path)).is_err());
    fs::create_dir_all(ws.join("gen")).unwrap();
    let mine = "someone's own file, written while the recycle was stopped\n";
    fs::write(ws.join(&new_path), mine).unwrap();
    for round in 0..2 {
        let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
        let said = format!("{}{}", out.stdout, out.stderr);
        eprintln!("continue {round}: exit {}: {said}", out.code);
        assert_ne!(out.code, 0, "the run must stop at {new_path}: {said}");
        assert!(said.contains(&new_path), "names {new_path}: {said}");
        assert_eq!(
            fs::read_to_string(ws.join(&new_path)).unwrap(),
            mine,
            "{new_path} kept byte for byte"
        );
    }
}

/// R3-E: the abandon's way to drop the tree, `git worktree remove <tree>`
/// "(git refuses while it holds changes or untracked files; `--force` would
/// delete everything in it, the carried build output and any work
/// included)", reads as safe for what git does not refuse on. But plain
/// `worktree remove` deletes every git-IGNORED file without a word: the
/// carried build output, and ignored work (`.env`, `*.local`) written after
/// the rescue, which nothing holds.
#[test]
fn review_r3_the_abandon_advice_deletes_ignored_work() {
    if !sudo_ok("review_r3_the_abandon_advice_deletes_ignored_work") {
        return;
    }
    let (w, _c1, c2) = setup("rv3-abandon-ignored");
    let ws = w.ws("agent-1");
    kill(&w, "ws-recycle:switched-unmarked", &c2);
    // Work the agent does in the (clean, switched) tree after the stop.
    write(&ws, ".env", "SECRET=2, written after the stop\n");
    assert_eq!(
        w.git(&ws, &["status", "--porcelain"]),
        "",
        "git sees it clean"
    );
    let out = ck(&w, &["ws", "new", "agent-2", "--abandon"]);
    eprintln!("abandon: exit {}: {}{}", out.code, out.stdout, out.stderr);
    assert_eq!(out.code, 0);
    let all = format!("{}{}", out.stdout, out.stderr);
    let start = all.find("worktree remove").expect("advice printed");
    eprintln!(
        "advice: ...{}",
        &all[start.saturating_sub(80)..(start + 300).min(all.len())]
    );
    // Follow it as printed (no --force).
    let removed = w.git_out(&w.proj(), &["worktree", "remove", ws.to_str().unwrap()]);
    eprintln!("worktree remove: exit {}", removed.code);
    assert!(
        ws.join(".env").exists(),
        "following the printed advice deleted .env written after the rescue (and target/)"
    );
}

/// R3-F: a `--detach` recycle stopped after it moved HEAD; the agent works
/// on in the (complete) tree and commits on the detached HEAD. `--continue`
/// refuses (HEAD moved) and points at `--abandon`, whose advice is `git
/// worktree remove <tree>`: git removes it without a word, and the commit,
/// which only that worktree's HEAD held, is left dangling for `gc`. The
/// advice never checks for commits only the tree's detached HEAD holds.
#[test]
fn review_r3_the_abandon_advice_strands_a_detached_commit() {
    if !sudo_ok("review_r3_the_abandon_advice_strands_a_detached_commit") {
        return;
    }
    let (w, _c1, c2) = setup("rv3-abandon-detached");
    let ws = w.ws("agent-1");
    let out = w.ckpt_crash(
        "ws-recycle:switched-unmarked",
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--detach",
            "--rev",
            &c2,
        ],
    );
    assert!(
        out.stdout.contains("CRASH-POINT"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    write(&ws, "work.txt", "committed after the stop\n");
    w.git(&ws, &["add", "work.txt"]);
    w.git(&ws, &["commit", "-q", "-m", "work on the detached HEAD"]);
    let work = w.git(&ws, &["rev-parse", "HEAD"]).trim().to_string();
    let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    eprintln!("continue: exit {}: {}{}", out.code, out.stdout, out.stderr);
    let out = ck(&w, &["ws", "new", "agent-2", "--abandon"]);
    eprintln!("abandon: exit {}: {}{}", out.code, out.stdout, out.stderr);
    assert_eq!(out.code, 0);
    assert!(out.stdout.contains("worktree remove"), "advice printed");
    let removed = w.git_out(&w.proj(), &["worktree", "remove", ws.to_str().unwrap()]);
    eprintln!("worktree remove: exit {}", removed.code);
    let holders = w.git(
        &w.proj(),
        &["for-each-ref", "--contains", &work, "--format=%(refname)"],
    );
    assert!(
        removed.code != 0 || !holders.trim().is_empty(),
        "following the abandon's advice left commit {work} on no ref (dangling)"
    );
}
