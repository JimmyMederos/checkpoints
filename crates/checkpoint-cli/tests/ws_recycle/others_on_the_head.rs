//! What else moves, or relies on, the head that a recycle saves onto.

use super::*;

const RECYCLE: [&str; 6] = [
    "ws",
    "new",
    "agent-2",
    "--recycle-from",
    "agent-1",
    "--sudo-scan",
];

fn id_of(w: &World, name: &str) -> String {
    text(&record_by_name(w, name), &["workspace_id"]).to_string()
}

/// A run of `ckpt protect`, or a reclaim, that has the workspace could move
/// its head after the recycle has proven it: the recycle is refused, and
/// changes nothing. The other way round they are refused.
#[test]
fn a_recycle_and_the_holder_of_the_reclaim_lock_keep_apart() {
    if !sudo_ok("a_recycle_and_the_holder_of_the_reclaim_lock_keep_apart") {
        return;
    }
    let (w, c1, c2) = world("recycle-locked");
    let ws = agent_day(&w, "agent-1", &c1);
    let id = id_of(&w, "agent-1");
    let before = snapshot(&ws);
    let lock = w.store().join(format!("workspaces/.reclaim-{id}.lock"));
    let lock = fs::File::create(lock).unwrap();
    lock.try_lock().unwrap();
    let recycle = [&RECYCLE[..], &["--rev", &c2]].concat();
    let out = ck(&w, &recycle);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/busy", "{}", out.stderr);
    assert_untouched(&w, &ws, &before, 1);
    let _ = lock.unlock();

    // So is the `--continue` of one that was killed, which can save again.
    let out = w.ckpt_crash("ws-recycle:intent-recorded", &recycle);
    assert!(out.stdout.contains("CRASH-POINT"), "{}", out.stderr);
    lock.try_lock().unwrap();
    let resume = ["ws", "new", "agent-2", "--continue", "--sudo-scan"];
    assert_eq!(ck(&w, &resume).code_word(), "ws/busy");
    drop(lock);
    ok(&w, &["ws", "new", "agent-2", "--abandon"]);

    let out = paused_recycle(&w, &c2, || {
        let out = ck(&w, &["ws", "reclaim", "agent-1", "--yes"]);
        assert_eq!(out.code_word(), "ws/busy", "{}", out.stderr);
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

/// A `load` of the workspace's head that was killed goes on from the head as
/// it was: neither a recycle nor the `--continue` of one saves onto it first.
#[test]
fn a_recycle_leaves_the_head_of_an_unfinished_load_alone() {
    if !sudo_ok("a_recycle_leaves_the_head_of_an_unfinished_load_alone") {
        return;
    }
    for begun in [false, true] {
        let (w, c1, c2) = world("recycle-load");
        let ws = agent_day(&w, "agent-1", &c2);
        let id = id_of(&w, "agent-1");
        ok(&w, &["ws", "save", "agent-1"]);
        let mut recycle = [&RECYCLE[..], &["--rev", &c1]].concat();
        if begun {
            let out = w.ckpt_crash("ws-recycle:intent-recorded", &recycle);
            assert!(out.stdout.contains("CRASH-POINT"), "{}", out.stderr);
            recycle = vec!["ws", "new", "agent-2", "--continue", "--sudo-scan"];
        }
        let consent = ["--accept-different-root", "--yes", "--confirm-unusual"];
        let load = [&["load", id.as_str()], &consent[..]].concat();
        let out = w.ckpt_crash("restore:mid-write", &load);
        assert!(out.stdout.contains("CRASH-POINT"), "{}", out.stderr);
        write(&ws, "notes/HANDOFF.md", "and what came after the save\n");

        let out = ck(&w, &recycle);
        assert_eq!(out.code, 1, "{begun}: {}{}", out.stdout, out.stderr);
        let refused = "ws/interrupted-restore-present";
        assert_eq!(out.code_word(), refused, "{begun}: {}", out.stderr);
        ok(&w, &[&["load", "--continue"], &consent[..]].concat());
        ok(&w, &recycle);
    }
}

/// A `ws save` that comes after the recycle has proven the head leaves that at
/// another checkpoint than the one that the recycle would record as the rescue.
#[test]
fn a_save_between_the_proof_and_the_record_stops_the_recycle() {
    if !sudo_ok("a_save_between_the_proof_and_the_record_stops_the_recycle") {
        return;
    }
    let (w, c1, c2) = world("recycle-late-save");
    let ws = agent_day(&w, "agent-1", &c1);
    let mut before = Vec::new();
    let out = paused_at("ws-recycle:proven-before-intent", &w, &c2, || {
        write(&ws, "notes/HANDOFF.md", "and what came after the proof\n");
        ok(&w, &["ws", "save", "agent-1"]);
        before = snapshot(&ws);
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/busy", "{}", out.stderr);
    assert_untouched(&w, &ws, &before, 1);
    ok(&w, &[&RECYCLE[..], &["--rev", &c2]].concat());
}
