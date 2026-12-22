//! Review round 4 regressions around synced placement and moved-aside edits.

use super::*;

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

/// The `.ckpt-recycle-*` staging directory beside the tree, if any.
fn r4_staging(ws: &Path) -> Option<std::path::PathBuf> {
    fs::read_dir(ws.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(".ckpt-recycle-"))
        })
}

/// Every file under `dir` whose content is `want`.
fn r4_holding(dir: &Path, want: &str, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        let meta = fs::symlink_metadata(&p).unwrap();
        if meta.is_dir() {
            r4_holding(&p, want, out);
        } else if meta.is_file() && fs::read_to_string(&p).is_ok_and(|t| t == want) {
            out.push(p);
        }
    }
}

/// R4-A: under `--no-sync` a resumed run takes ANY wrong bytes at a path of
/// the new commit the rescue did not hold exactly so for "torn by a power
/// loss": an edit made in the tree after the stop (bin/run.sh, which the
/// stopped run had placed), and a file written at a path the stopped run
/// had NOT placed yet (gen/g29.txt). Both are moved out of the tree into
/// the staging directory, saved nowhere, and the run finishes; and the same
/// output then says the staging directory "holds staged copies nothing
/// needs ... nothing reads them: `rm -rf -- <staging>`". Following it
/// deletes the only copy of both.
#[test]
fn review_r4_no_sync_continue_moves_edits_aside_then_advises_rm_rf() {
    if !sudo_ok("review_r4_no_sync_continue_moves_edits_aside_then_advises_rm_rf") {
        return;
    }
    let (w, _c1, c2) = setup("rv4-nosync-edit");
    let ws = w.ws("agent-1");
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
    // No power loss: work done in the tree after the stop.
    fs::write(ws.join("bin/run.sh"), "EDIT after the stop\n").unwrap();
    assert!(!ws.join("gen/g29.txt").exists(), "not placed yet");
    fs::create_dir_all(ws.join("gen")).unwrap();
    fs::write(ws.join("gen/g29.txt"), "USER file after the stop\n").unwrap();
    let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    let all = format!("{}{}", out.stdout, out.stderr);
    eprintln!("continue: exit {}: {all}", out.code);
    if out.code != 0 {
        // A refusal that keeps both in the tree is the safe outcome.
        assert_eq!(
            fs::read_to_string(ws.join("bin/run.sh")).unwrap(),
            "EDIT after the stop\n"
        );
        return;
    }
    let staging = r4_staging(&ws).expect("the edits were moved into the staging directory");
    let mut held = Vec::new();
    r4_holding(&staging, "EDIT after the stop\n", &mut held);
    r4_holding(&staging, "USER file after the stop\n", &mut held);
    eprintln!("only copies: {held:?}");
    let advice = format!("rm -rf -- '{}'", staging.display());
    assert!(
        !(held.len() == 2 && all.contains(&advice)),
        "the edits' only copies are in {} and the output says `{advice}` (nothing reads them)",
        staging.display()
    );
}

/// R4-B: the same moved-aside edit, then the run stops in the git switch
/// (a branch of the new name made meanwhile) and is abandoned: the abandon
/// says the staging directory holds "files of the new commit not yet
/// placed" and to `rm -rf` it, which deletes the moved-aside edit.
#[test]
fn review_r4_abandon_advises_rm_rf_of_moved_aside_edits() {
    if !sudo_ok("review_r4_abandon_advises_rm_rf_of_moved_aside_edits") {
        return;
    }
    let (w, c1, c2) = setup("rv4-nosync-abandon");
    let ws = w.ws("agent-1");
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
    fs::write(ws.join("bin/run.sh"), "EDIT after the stop\n").unwrap();
    w.git(&w.proj(), &["branch", "agent-2", &c1]);
    let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    eprintln!("continue: exit {}: {}{}", out.code, out.stdout, out.stderr);
    let out = ck(&w, &["ws", "new", "agent-2", "--abandon"]);
    let all = format!("{}{}", out.stdout, out.stderr);
    eprintln!("abandon: exit {}: {all}", out.code);
    let Some(staging) = r4_staging(&ws) else {
        return;
    };
    let mut held = Vec::new();
    r4_holding(&staging, "EDIT after the stop\n", &mut held);
    let in_tree = fs::read_to_string(ws.join("bin/run.sh")).unwrap_or_default();
    eprintln!("in tree: {in_tree:?}; in staging: {held:?}");
    assert!(
        !(in_tree != "EDIT after the stop\n" && !held.is_empty() && all.contains("rm -rf")),
        "the edit's only copy is in {} and the abandon says to rm -rf it",
        staging.display()
    );
}

/// Round 4, finding 5c: an abandon in the clearing phase before anything was
/// removed puts the old workspace back even when a file was added since: the
/// rescue's every path is still there with its bytes, and the new file is
/// just extra (kept, and said to be in no rescue).
#[test]
fn review_r4_abandon_in_clearing_with_a_file_added_puts_everything_back() {
    if !sudo_ok("review_r4_abandon_in_clearing_with_a_file_added_puts_everything_back") {
        return;
    }
    let (w, _c1, c2) = setup("rv4-abandon-added");
    let ws = w.ws("agent-1");
    kill(&w, "ws-recycle:clearing-recorded", &c2);
    write(&ws, "notes/LATER.md", "written after the stop\n");
    let before = snapshot(&ws);
    let out = ck(&w, &["ws", "new", "agent-2", "--abandon"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert_eq!(out.code, 0, "{said}");
    assert!(said.contains("released workspace again"), "{said}");
    assert!(said.contains("added since"), "{said}");
    assert_eq!(snapshot(&ws), before, "nothing changed");
    assert_eq!(state_of(&w, "agent-1"), "ready");
    assert_eq!(state_of(&w, "agent-2"), "absent");
}

/// Round 4, finding 5a: a resume past the clearing runs the holder scan
/// before it touches the tree, and a refusal there changes nothing.
#[test]
fn review_r4_a_resume_past_the_clearing_scans_for_holders_first() {
    if !sudo_ok("review_r4_a_resume_past_the_clearing_scans_for_holders_first") {
        return;
    }
    let (w, _c1, c2) = setup("rv4-resume-holder");
    let ws = w.ws("agent-1");
    kill(&w, "ws-recycle:cleared-unplaced", &c2);
    let before = snapshot(&ws);
    let sitting = Sitting::in_dir(&ws);
    let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    drop(sitting);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert_ne!(out.code, 0, "{said}");
    assert!(said.contains("ws/recycle-in-use"), "{said}");
    assert!(said.contains("--continue"), "{said}");
    assert_eq!(snapshot(&ws), before, "nothing placed while in use");
    assert_eq!(state_of(&w, "agent-2"), "creating");
    let out = ck(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_exact(&w, &ws, &c2, "after the holder went");
}

/// H204: a recycle that is continued leaves the store out of Git's reach, as
/// any `ws new` does. One that is abandoned adds nothing to the repository.
#[test]
fn a_continued_recycle_excludes_the_store_and_an_abandoned_one_adds_nothing() {
    for (flag, added) in [("--continue", true), ("--abandon", false)] {
        let (w, _, c2) = setup("review4-exclude");
        kill(&w, "ws-recycle:intent-recorded", &c2);
        let exclude = w.proj().join(".git/info/exclude");
        // As an older ckpt left it. (The marker's line is not the store's.)
        fs::write(&exclude, "/.ckptignore\n.checkpoint-workspace\n").unwrap();
        let mut args = vec!["ws", "new", "agent-2", flag];
        if added {
            args.push("--sudo-scan");
        }
        let out = ck(&w, &args);
        assert_eq!(out.code, 0, "{flag}: {}{}", out.stdout, out.stderr);
        let text = fs::read_to_string(&exclude).unwrap();
        assert_eq!(text.contains("\n/.checkpoints\n"), added, "{flag}: {text}");
        let said = out.stdout.contains("added /.checkpoints to");
        assert_eq!(said, added, "{flag}: {}", out.stdout);
    }
}
