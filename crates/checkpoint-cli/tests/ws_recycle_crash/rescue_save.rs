//! The rescue's save publishes its checkpoint and tags the head under one
//! store lock (`save_and_tag_once`). A kill between the two
//! (`ws-save:saved-head-untagged`, the store's step) leaves the checkpoint
//! published and the head untagged, at each place a recycle saves: before
//! the intent (nothing recorded, nothing changed: a rerun recycles), when a
//! resumed run proves the untouched tree again, and when a resumed clearing
//! saves what changed since the proof. The next run finishes it exactly and
//! the rescue holds every file.

use super::*;

const SEAM: &str = "ws-save:saved-head-untagged";

fn killed(w: &World, args: &[&str]) {
    let out = w.ckpt_crash(SEAM, args);
    assert_ne!(out.code, 0, "did not crash: {}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains(&format!("CRASH-POINT {SEAM}")),
        "{}{}",
        out.stdout,
        out.stderr
    );
}

fn continued(w: &World, ws: &Path, c2: &str, what: &str) {
    let out = ck(
        w,
        &[
            "ws",
            "new",
            "agent-2",
            "--continue",
            "--sudo-scan",
            "--json",
        ],
    );
    assert_eq!(out.code, 0, "{what}: {}{}", out.stdout, out.stderr);
    assert_eq!(text(&out.json(), &["action"]), "recycled", "{what}");
    finished(w, ws, c2, what);
}

fn finished(w: &World, ws: &Path, c2: &str, what: &str) {
    assert_eq!(state_of(w, "agent-2"), "ready", "{what}");
    assert_eq!(state_of(w, "agent-1"), "recycled", "{what}");
    assert_exact(w, ws, c2, what);
    assert_rescued(w, what);
}

#[test]
fn a_kill_in_the_rescue_save_before_the_intent_changes_nothing() {
    if !sudo_ok("a_kill_in_the_rescue_save_before_the_intent_changes_nothing") {
        return;
    }
    let (w, _c1, c2) = setup("rs-first");
    let ws = w.ws("agent-1");
    let before = snapshot(&ws);
    let records = w.records().len();
    let recycle = [
        "ws",
        "new",
        "agent-2",
        "--recycle-from",
        "agent-1",
        "--sudo-scan",
        "--rev",
        &c2,
    ];
    killed(&w, &recycle);
    assert_eq!(state_of(&w, "agent-2"), "absent");
    assert_eq!(state_of(&w, "agent-1"), "ready");
    assert_eq!(w.records().len(), records);
    assert_eq!(snapshot(&ws), before, "the tree was changed");
    let mut again = recycle.to_vec();
    again.push("--json");
    let out = ck(&w, &again);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&out.json(), &["action"]), "recycled");
    finished(&w, &ws, &c2, "rerun");
}

#[test]
fn a_kill_in_the_rescue_save_of_a_resumed_untouched_tree_continues() {
    if !sudo_ok("a_kill_in_the_rescue_save_of_a_resumed_untouched_tree_continues") {
        return;
    }
    let (w, _c1, c2) = setup("rs-intent");
    let ws = w.ws("agent-1");
    kill(&w, "ws-recycle:intent-recorded", &c2);
    // Something to save again: the resumed run proves the tree anew.
    write(&ws, "notes/later.md", "written after the intent\n");
    let before = snapshot(&ws);
    killed(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    assert_eq!(state_of(&w, "agent-2"), "creating");
    assert_eq!(state_of(&w, "agent-1"), "recycling");
    assert_eq!(snapshot(&ws), before, "the tree was changed");
    continued(&w, &ws, &c2, "resumed intent");
    let back = w.base.join("restored");
    assert_eq!(
        fs::read_to_string(back.join("notes/later.md")).unwrap(),
        "written after the intent\n"
    );
}

#[test]
fn a_kill_in_the_rescue_save_of_a_resumed_clearing_continues() {
    if !sudo_ok("a_kill_in_the_rescue_save_of_a_resumed_clearing_continues") {
        return;
    }
    let (w, _c1, c2) = setup("rs-clear");
    let ws = w.ws("agent-1");
    kill(&w, "ws-recycle:mid-clear", &c2);
    // Written since the proof: one more rescue checkpoint, saved first.
    write(&ws, "notes/later.md", "written mid-clear\n");
    killed(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    assert_eq!(state_of(&w, "agent-2"), "creating");
    assert_eq!(state_of(&w, "agent-1"), "recycling");
    assert_eq!(
        fs::read_to_string(ws.join("notes/later.md")).unwrap(),
        "written mid-clear\n",
        "a file the rescue did not record was removed"
    );
    continued(&w, &ws, &c2, "resumed clearing");
    let back = w.base.join("restored");
    assert_eq!(
        fs::read_to_string(back.join("notes/later.md")).unwrap(),
        "written mid-clear\n"
    );
}
