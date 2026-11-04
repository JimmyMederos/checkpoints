//! Review round 7 reproductions.

use super::*;

fn ckpt_locks(w: &World) -> Vec<String> {
    let common = w.proj().join(".git").join("worktrees");
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&common) {
        for e in entries.flatten() {
            if let Ok(text) = std::fs::read_to_string(e.path().join("locked")) {
                if text.starts_with("ckpt ") {
                    out.push(format!("{}: {}", e.path().display(), text.trim()));
                }
            }
        }
    }
    out
}

/// R7-1: the fast run stopped with its locked registration still in the
/// scratch (`ws-restore:git-registered-unmoved`), and the owner ran `git
/// init` in the tree. `--continue`: attach meets the owner's `.git`, refuses
/// (files only), and the run says "fix what git reported, then --continue,
/// or --abandon". `--abandon`: the scratch registration is "provably this
/// run's" (lock + marker), so it refused and said to `--continue`. Neither
/// got out. Now a `.git` at the target that is not the run's registration
/// makes nothing there provably the run's: `--continue` refuses naming
/// `--abandon`, and `--abandon` lets go: the run's lock comes off, the
/// owner's `.git` and every file stay, and nothing says to reclaim.
#[test]
fn review_r7_owners_git_init_with_a_scratch_registration_is_stuck_both_ways() {
    let w = World::new("rv7-init-scratch");
    kill(&w, "ws-restore:git-registered-unmoved", &[]);
    let ws = w.ws("agent");
    w.git(&ws, &["init", "-q"]);
    let cont = w.ckpt(&["ws", "new", "agent", "--continue"]);
    let said_c = format!("{}{}", cont.stdout, cont.stderr);
    eprintln!("continue exit {} {}: {said_c}", cont.code, cont.code_word());
    let ab = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    let said_a = format!("{}{}", ab.stdout, ab.stderr);
    eprintln!("abandon exit {} {}: {said_a}", ab.code, ab.code_word());
    assert!(
        cont.code == 0 || ab.code == 0,
        "neither --continue ({}) nor --abandon ({}) gets out",
        cont.code_word(),
        ab.code_word()
    );
    assert!(said_c.contains("--abandon"), "{said_c}");
    assert_eq!(ab.code, 0, "{said_a}");
    assert!(!said_a.contains("reclaim"), "{said_a}");
    assert!(ckpt_locks(&w).is_empty(), "{:?}", ckpt_locks(&w));
    assert!(
        said_a.contains("worktree remove"),
        "names how to drop the scratch registration: {said_a}"
    );
    assert!(w.records().is_empty());
    assert!(ws.join(".git").is_dir(), "the owner's .git is kept");
    // The scratch it leaves is named by the next plan for what it is: a
    // registration's `.git`, with the commands that drop both.
    let plan = w.ckpt(&["ws", "new", "other", "--dry-run", "--json"]);
    let notes = format!("{:?}", plan.json());
    assert!(notes.contains("registration git still has"), "{notes}");
    assert!(notes.contains("worktree remove"), "{notes}");
}

/// The state a `git worktree repair` that failed (or a kill just before
/// it) leaves: attach moved the `.git` into the tree and removed the
/// scratch BEFORE `repair`, so the registration's `gitdir` still names
/// `<scratch>/<name>/.git`, whose parent is gone.
fn repair_not_run(w: &World) -> std::path::PathBuf {
    kill(w, "ws-restore:git-registered-unmoved", &[]);
    let ws = w.ws("agent");
    let scratch = w
        .ws_root_names()
        .into_iter()
        .find(|n| n.ends_with("-git"))
        .expect("the git scratch");
    let root = ws.parent().unwrap().to_path_buf();
    std::fs::rename(root.join(&scratch).join("slot-01/.git"), ws.join(".git")).unwrap();
    std::fs::remove_dir(root.join(&scratch).join("slot-01")).unwrap();
    std::fs::remove_dir(root.join(&scratch)).unwrap();
    assert_eq!(ckpt_locks(w).len(), 1, "the run's lock is on");
    ws
}

/// R7-2: from that state `--continue` should finish (the registration
/// carries the run's lock; `repair` is all that is left). Instead
/// `registration_of` cannot resolve the back-pointer (its parent is gone),
/// so the tree's own `.git` is taken for the owner's, the tree is released
/// as "a .git of its own, which is not this repository's", the record is
/// dropped, and ckpt's lock stays on the registration forever (the
/// permanent-refusal release never calls `release_lock`).
#[test]
fn review_r7_continue_after_an_unrun_repair_releases_and_leaks_the_lock() {
    let w = World::new("rv7-repair-cont");
    let _ws = repair_not_run(&w);
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    eprintln!("continue exit {} {}: {said}", out.code, out.code_word());
    let locks = ckpt_locks(&w);
    assert!(
        locks.is_empty() || !w.records().is_empty(),
        "the run's record is gone but ckpt's lock stays: {locks:?}"
    );
    assert!(
        !said.contains("not this repository's"),
        "this repository's own worktree .git called foreign: {said}"
    );
    assert_eq!(
        out.code, 0,
        "the run this lock proves is not finished: {said}"
    );
    assert!(ckpt_locks(&w).is_empty(), "{:?}", ckpt_locks(&w));
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    assert!(
        list.contains(&format!("worktree {}", _ws.display())),
        "{list}"
    );
    assert!(!list.contains("prunable"), "{list}");
    assert_eq!(w.git(&_ws, &["status", "--porcelain"]), "");
}

/// R7-2b: same state, a commit in the tree, then `--abandon`: it lets go
/// (right), but tells the owner the tree "is not a git worktree" and
/// "holds a .git of its own, which is not this repository's".
#[test]
fn review_r7_abandon_after_an_unrun_repair_calls_the_worktree_foreign() {
    let w = World::new("rv7-repair-ab");
    let ws = repair_not_run(&w);
    w.git(&ws, &["read-tree", "HEAD"]);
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
    let ab = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    let said = format!("{}{}", ab.stdout, ab.stderr);
    eprintln!("abandon exit {} {}: {said}", ab.code, ab.code_word());
    assert_eq!(ab.code, 0, "{said}");
    assert!(ckpt_locks(&w).is_empty(), "{:?}", ckpt_locks(&w));
    assert!(
        !said.contains("not this repository's"),
        "this repository's own worktree .git called foreign: {said}"
    );
    assert!(!said.contains("reclaim"), "{said}");
    assert!(w.records().is_empty());
    assert!(ws.join("work.txt").exists());
    // The release pointed the registration at the tree: no prune takes it.
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    assert!(
        list.contains(&format!("worktree {}", ws.display())),
        "{list}"
    );
    assert!(!list.contains("prunable"), "{list}");
}

/// R7-3: a fast run stopped after the attach was recorded and its lock let
/// go (`ws-new:attached-record-unfinished`); the marker went (`git clean
/// -fdx`). `--continue` refuses (not provable) and says: move it with `git
/// worktree move ... <elsewhere>` "and run --continue again". Followed, the
/// next `--continue` refuses again, with `ws/new-staging-refused` (the
/// record is in phase `attached`, so its staging is "not removed; look at
/// it, then remove it yourself"): there is no staging to look at.
#[test]
fn review_r7_continue_advice_after_the_attach_leads_to_a_staging_refusal() {
    let w = World::new("rv7-move-attached");
    kill(&w, "ws-new:attached-record-unfinished", &[]);
    let ws = w.ws("agent");
    std::fs::remove_file(ws.join(".checkpoint-workspace")).unwrap();
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    eprintln!("continue exit {} {}: {said}", out.code, out.code_word());
    assert_eq!(out.code_word(), "ws/new-target-exists", "{said}");
    // After the attach the only way out offered is `--abandon`.
    assert!(
        !said.contains("--continue again") && !said.contains("worktree move"),
        "{said}"
    );
    assert!(said.contains("--abandon"), "{said}");
    // Moved away by hand anyway: `--continue` still says only `--abandon`,
    // never a staging refusal.
    let elsewhere = w.base.join("moved-away");
    w.git(
        &w.proj(),
        &[
            "worktree",
            "move",
            ws.to_str().unwrap(),
            elsewhere.to_str().unwrap(),
        ],
    );
    let again = w.ckpt(&["ws", "new", "agent", "--continue"]);
    let said = format!("{}{}", again.stdout, again.stderr);
    eprintln!(
        "continue again exit {} {}: {said}",
        again.code,
        again.code_word()
    );
    assert_ne!(
        again.code_word(),
        "ws/new-staging-refused",
        "the advice said to run --continue again: {said}"
    );
    assert!(said.contains("--abandon"), "{said}");
    let ab = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    assert_eq!(ab.code, 0, "{}{}", ab.stdout, ab.stderr);
    assert!(w.records().is_empty());
    assert_eq!(w.git(&elsewhere, &["status", "--porcelain"]), "");
}
