//! Real-process kill proofs for `ckpt ws new --recycle` (docs/HAZARDS.md
//! H151).
//!
//! Every seam in `checkpoint_format::seam::WS_RECYCLE_CRASH_POINTS` is armed
//! in a child `ckpt`, which aborts there. A cold reader then finds the old
//! workspace `recycling` (or, at the last seam, `recycled`) and the new one
//! `creating`; before the clearing the tree is exactly as the agent left it.
//! `--continue` finishes it into the exact new tree (git's checkout of the
//! commit outside the carried build output, a clean `git status`, git's own
//! index), and the previous agent's files come back whole from `ws restore
//! --to`: no byte the rescue does not hold was removed at any seam.
//! `--abandon` before the clearing puts the old workspace back as it was;
//! after it, it keeps the rescue and leaves the tree standing. The executed
//! set is asserted equal to the declared slice.
//!
//! Needs passwordless sudo for `--sudo-scan` (see `ws_recycle.rs`).
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_new_support.rs"]
mod support;

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

use support::{snapshot, text, write, Entry, Out, World};

const LIMIT: Duration = Duration::from_secs(120);

fn sudo_ok(test: &str) -> bool {
    let ok = std::process::Command::new("sudo")
        .args(["-n", "true"])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("SKIPPED {test}: needs passwordless sudo for --sudo-scan");
    }
    ok
}

fn ck(w: &World, args: &[&str]) -> Out {
    w.ckpt_within(&[], args, LIMIT)
}

fn rev(w: &World, name: &str) -> String {
    w.git(&w.proj(), &["rev-parse", name]).trim().to_string()
}

/// A project (ignore rules committed, a saved head), a workspace `agent-1`
/// at `c1` with a day's work in it, released, and `c2` to recycle into.
fn setup(tag: &str) -> (World, String, String) {
    let w = World::new(tag);
    let proj = w.proj();
    write(&proj, ".gitignore", "target/\n.env\n");
    write(&proj, ".ckptignore", "target/\n");
    let exclude = proj.join(".git/info/exclude");
    let kept: String = fs::read_to_string(&exclude)
        .unwrap()
        .lines()
        .filter(|l| *l != "/.ckptignore")
        .map(|l| format!("{l}\n"))
        .collect();
    fs::write(&exclude, kept).unwrap();
    for i in 0..20 {
        write(&proj, &format!("keep/k{i:02}.txt"), &format!("kept {i}\n"));
    }
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "c1"]);
    let c1 = rev(&w, "HEAD");
    write(&proj, "src/main.rs", "fn main() { println!(\"c2\"); }\n");
    fs::remove_file(proj.join("two.txt")).unwrap();
    fs::remove_dir_all(proj.join("src/deep")).unwrap();
    write(&proj, "src/deep", "now a file\n");
    fs::set_permissions(proj.join("bin/run.sh"), fs::Permissions::from_mode(0o644)).unwrap();
    for i in 0..30 {
        write(
            &proj,
            &format!("gen/g{i:02}.txt"),
            &format!("generated {i}\n"),
        );
    }
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "c2"]);
    let c2 = rev(&w, "HEAD");
    assert_eq!(ck(&w, &["save", "-m", "project"]).code, 0);
    let out = ck(&w, &["ws", "new", "agent-1", "--rev", &c1, "--no-sync"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let ws = w.ws("agent-1");
    write(&ws, "target/debug/app", "built\n");
    write(&ws, ".env", "SECRET=1\n");
    write(&ws, "notes/HANDOFF.md", "handoff\n");
    write(&ws, "keep/k03.txt", "edited, not committed\n");
    assert_eq!(ck(&w, &["ws", "release", "agent-1"]).code, 0);
    (w, c1, c2)
}

fn state_of(w: &World, name: &str) -> String {
    w.records()
        .iter()
        .find(|r| text(r, &["name"]) == name)
        .map(|r| text(r, &["state"]).to_string())
        .unwrap_or_else(|| "absent".to_string())
}

fn old_id(w: &World) -> String {
    w.records()
        .iter()
        .find(|r| text(r, &["name"]) == "agent-1")
        .map(|r| text(r, &["workspace_id"]).to_string())
        .unwrap()
}

fn kill(w: &World, seam: &str, c2: &str) {
    let out = w.ckpt_crash(
        seam,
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
    assert_ne!(
        out.code, 0,
        "{seam}: did not crash: {}{}",
        out.stdout, out.stderr
    );
    assert!(
        out.stdout.contains(&format!("CRASH-POINT {seam}")),
        "{seam}: {}{}",
        out.stdout,
        out.stderr
    );
}

fn rebuildable(path: &str) -> bool {
    path == "target" || path.starts_with("target/")
}

fn assert_exact(w: &World, ws: &Path, commit: &str, seam: &str) {
    let ours: Vec<(String, Entry)> = snapshot(ws)
        .into_iter()
        .filter(|(p, _)| !rebuildable(p))
        .collect();
    assert_eq!(ours, w.git_checkout_snapshot(commit), "{seam}: the tree");
    assert_eq!(w.git(ws, &["status", "--porcelain"]), "", "{seam}: status");
    assert_eq!(w.git(ws, &["rev-parse", "HEAD"]).trim(), commit, "{seam}");
    let dir = w.base.join("reference-index");
    w.git(
        &w.proj(),
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            dir.to_str().unwrap(),
            commit,
        ],
    );
    let theirs = w.staged(&dir);
    w.git(
        &w.proj(),
        &["worktree", "remove", "--force", dir.to_str().unwrap()],
    );
    assert_eq!(w.staged(ws), theirs, "{seam}: the index");
}

/// The previous agent's files come back whole from the rescue.
fn assert_rescued(w: &World, seam: &str) {
    let back = w.base.join("restored");
    let id = old_id(w);
    let out = ck(
        w,
        &[
            "ws",
            "restore",
            &id,
            "--to",
            back.to_str().unwrap(),
            "--yes",
        ],
    );
    assert_eq!(out.code, 0, "{seam}: {}{}", out.stdout, out.stderr);
    assert_eq!(
        fs::read_to_string(back.join(".env")).unwrap(),
        "SECRET=1\n",
        "{seam}"
    );
    assert_eq!(
        fs::read_to_string(back.join("notes/HANDOFF.md")).unwrap(),
        "handoff\n",
        "{seam}"
    );
    assert_eq!(
        fs::read_to_string(back.join("keep/k03.txt")).unwrap(),
        "edited, not committed\n",
        "{seam}"
    );
    assert_eq!(
        fs::read_to_string(back.join("two.txt")).unwrap(),
        "second commit\n",
        "{seam}"
    );
}

/// (seam, the tree is still the old one when it fires)
const CASES: &[(&str, bool)] = &[
    ("ws-recycle:intent-recorded", true),
    ("ws-recycle:staged-tree-untouched", true),
    ("ws-recycle:clearing-recorded", true),
    ("ws-recycle:mid-clear", false),
    // Inside the guarded removal: a rescued file moved aside, not unlinked.
    ("fs:aside-checked-before-unlink", false),
    ("ws-recycle:cleared-unplaced", false),
    ("ws-recycle:mid-place", false),
    ("ws-recycle:placed-git-unswitched", false),
    ("ws-recycle:head-moved-index-unwritten", false),
    ("ws-recycle:switched-unmarked", false),
    ("ws-recycle:marked-records-unfinished", false),
    ("ws-recycle:old-recycled-new-unready", false),
];

#[test]
fn every_recycle_seam_is_killed_and_recovered() {
    if !sudo_ok("every_recycle_seam_is_killed_and_recovered") {
        return;
    }
    let mut executed: Vec<&str> = Vec::new();
    for (seam, untouched) in CASES {
        eprintln!("== {seam}");
        let (w, _c1, c2) = setup(&format!(
            "rc-{}",
            seam.trim_start_matches("ws-recycle:").replace(':', "-")
        ));
        let ws = w.ws("agent-1");
        let before = snapshot(&ws);
        let built = fs::metadata(ws.join("target/debug/app")).unwrap().ino();
        kill(&w, seam, &c2);
        assert_eq!(state_of(&w, "agent-2"), "creating", "{seam}");
        let old = state_of(&w, "agent-1");
        if *seam == "ws-recycle:old-recycled-new-unready" {
            assert_eq!(old, "recycled", "{seam}");
        } else {
            assert_eq!(old, "recycling", "{seam}");
            let out = ck(&w, &["ws", "list"]);
            assert!(out.stdout.contains("RECYCLING"), "{seam}: {}", out.stdout);
        }
        if *untouched {
            assert_eq!(snapshot(&ws), before, "{seam}: the tree was changed");
        }
        // The build output is never touched, at any seam.
        assert_eq!(
            fs::metadata(ws.join("target/debug/app")).unwrap().ino(),
            built
        );
        // A plain rerun names the interrupted run and does nothing.
        let out = ck(
            &w,
            &[
                "ws",
                "new",
                "agent-2",
                "--recycle-from",
                "agent-1",
                "--sudo-scan",
            ],
        );
        assert_eq!(out.code, 1, "{seam}: {}{}", out.stdout, out.stderr);
        assert_eq!(out.code_word(), "ws/new-interrupted", "{seam}");
        // Nothing else acts on the old workspace meanwhile.
        let out = ck(&w, &["ws", "reclaim", "agent-1", "--yes"]);
        assert_ne!(out.code, 0, "{seam}");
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
        assert_eq!(text(&out.json(), &["action"]), "recycled", "{seam}");
        assert_eq!(state_of(&w, "agent-2"), "ready", "{seam}");
        assert_eq!(state_of(&w, "agent-1"), "recycled", "{seam}");
        assert_exact(&w, &ws, &c2, seam);
        assert_eq!(
            fs::metadata(ws.join("target/debug/app")).unwrap().ino(),
            built
        );
        assert!(!ws.join(".env").exists(), "{seam}");
        let parent = support::names(ws.parent().unwrap());
        assert_eq!(parent, ["slot-01"], "{seam}: nothing left beside the tree");
        assert_rescued(&w, seam);
        executed.push(seam);
    }
    executed.sort_unstable();
    let mut declared: Vec<&str> = checkpoint_store::seam::WS_RECYCLE_CRASH_POINTS.to_vec();
    declared.sort_unstable();
    assert_eq!(executed, declared);
}

/// Before the clearing, `--abandon` puts the old workspace back exactly as
/// it was: ready, released, its tree untouched, nothing beside it, and the
/// name of the new one free.
#[test]
fn abandon_before_the_clearing_puts_everything_back() {
    if !sudo_ok("abandon_before_the_clearing_puts_everything_back") {
        return;
    }
    for seam in [
        "ws-recycle:intent-recorded",
        "ws-recycle:staged-tree-untouched",
        "ws-recycle:clearing-recorded",
    ] {
        let (w, _c1, c2) = setup("abandon-early");
        let ws = w.ws("agent-1");
        let before = snapshot(&ws);
        kill(&w, seam, &c2);
        let out = ck(&w, &["ws", "new", "agent-2", "--abandon"]);
        assert_eq!(out.code, 0, "{seam}: {}{}", out.stdout, out.stderr);
        assert_eq!(snapshot(&ws), before, "{seam}");
        assert_eq!(state_of(&w, "agent-1"), "ready", "{seam}");
        assert_eq!(state_of(&w, "agent-2"), "absent", "{seam}");
        let released = w
            .records()
            .into_iter()
            .find(|r| text(r, &["name"]) == "agent-1")
            .unwrap();
        assert!(
            released.as_object().unwrap().get("released_at").is_some(),
            "{seam}: still released"
        );
        assert_eq!(support::names(ws.parent().unwrap()), ["slot-01"], "{seam}");
        assert_eq!(w.git(&ws, &["branch", "--show-current"]).trim(), "agent-1");
        // And it can be recycled again.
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
        assert_eq!(out.code, 0, "{seam}: {}{}", out.stdout, out.stderr);
        assert_exact(&w, &ws, &c2, seam);
    }
}

/// After files were removed, `--abandon` removes nothing more and puts
/// nothing back: the old workspace keeps its rescue (`recycled`), the new
/// record goes, the tree stays where it is, unregistered.
#[test]
fn abandon_after_the_clearing_keeps_the_rescue_and_the_tree() {
    if !sudo_ok("abandon_after_the_clearing_keeps_the_rescue_and_the_tree") {
        return;
    }
    let (w, _c1, c2) = setup("abandon-late");
    let ws = w.ws("agent-1");
    kill(&w, "ws-recycle:mid-place", &c2);
    let left: Vec<String> = snapshot(&ws).into_iter().map(|(p, _)| p).collect();
    let out = ck(&w, &["ws", "new", "agent-2", "--abandon"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("nothing more was removed"),
        "{}",
        out.stdout
    );
    assert_eq!(state_of(&w, "agent-1"), "recycled");
    assert_eq!(state_of(&w, "agent-2"), "absent");
    let now: Vec<String> = snapshot(&ws).into_iter().map(|(p, _)| p).collect();
    assert_eq!(now, left, "abandon changed the tree");
    assert!(!ws.join(".checkpoint-workspace").exists());
    assert!(ws.join("target/debug/app").is_file());
    assert_rescued(&w, "abandon-late");
}

/// A `--continue` from a shell with another umask judges the tree by the
/// modes the recycle began with (recorded), not by its own.
#[test]
fn a_continue_under_another_umask_finishes() {
    if !sudo_ok("a_continue_under_another_umask_finishes") {
        return;
    }
    let (w, _c1, c2) = setup("umask");
    let ws = w.ws("agent-1");
    kill(&w, "ws-recycle:mid-place", &c2);
    let mut command = std::process::Command::new("sh");
    command
        .current_dir(w.proj())
        .args(["-c", "umask 0077 && exec \"$0\" \"$@\""])
        .arg(support::BIN)
        .args(["ws", "new", "agent-2", "--continue", "--sudo-scan"])
        .env("HOME", w.base.join("home"))
        .env_remove("CHECKPOINT_ALLOW_CRASH_POINTS")
        .env_remove("CHECKPOINT_CRASH_AT");
    let output = command.output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(state_of(&w, "agent-2"), "ready");
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
}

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
/// is torn (rewritten with other bytes) and another deleted (at the last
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
                fs::write(first, "torn by a power loss\n").unwrap();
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
    for round in 0..2 {
        let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
        eprintln!(
            "continue {round}: exit {}: {}{}",
            out.code, out.stdout, out.stderr
        );
        if out.code == 0 {
            assert_exact(&w, &ws, &c2, "torn");
            return;
        }
    }
    panic!("--continue cannot get past a placed file a power loss emptied");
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

/// The same truncation after a SYNCED recycle stopped: its placed files'
/// bytes were durable before their names, so wrong bytes there are an edit
/// made since, not a torn copy; the run stops, keeps it, and says how to go
/// on.
#[test]
fn a_placed_file_changed_after_a_synced_placement_is_kept() {
    if !sudo_ok("a_placed_file_changed_after_a_synced_placement_is_kept") {
        return;
    }
    let (w, _c1, c2) = setup("placed-edited");
    let ws = w.ws("agent-1");
    kill(&w, "ws-recycle:mid-place", &c2);
    let first = ws.join("bin/run.sh");
    fs::write(&first, "an edit after the placing\n").unwrap();
    let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-changed-after-proof");
    assert_eq!(
        fs::read_to_string(&first).unwrap(),
        "an edit after the placing\n"
    );
    // Moved out of the tree, the commit's file is written again.
    fs::rename(&first, w.base.join("kept-run.sh")).unwrap();
    let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_exact(&w, &ws, &c2, "placed-edited");
}
