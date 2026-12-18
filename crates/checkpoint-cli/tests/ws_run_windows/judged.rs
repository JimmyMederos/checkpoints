//! How other verbs judge a session: another boot, a workspace being made,
//! and reclaim, recycle and restore while a run is live.

use super::basics::finished_pid;
use super::*;

/// DESIGN §6: a session from an earlier boot of this machine is never read as
/// ended (a copy of this machine could share the store); a plain `ws
/// release` clears it on the person's word, `--undo` never does. One of
/// another installation is cannot-tell, and nothing clears it.
#[test]
fn a_session_from_another_boot_is_cannot_tell_until_a_person_says() {
    let w = world("run-boot");
    let boot = this_boot();
    let (guid, id) = boot.split_once('/').unwrap();
    let earlier = format!("{guid}/{}", id.parse::<i64>().unwrap() - 10_000_000);
    let runner = format!("{}:1", finished_pid());
    edit_record(&w, "w1", |r| r.set("session", session(&runner, &earlier)));
    let list = w.ckpt(&["ws", "list"]);
    assert!(
        list.stdout.contains("cannot tell") && list.stdout.contains("earlier boot"),
        "{}",
        list.stdout
    );
    let out = w.ckpt(&["ws", "run", "w1", "--", "cmd", "/c", "exit", "0"]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("ws/cannot-tell"), "{}", out.stderr);
    let report = w.ckpt(&["ws", "reclaim", "--stale", "--dry-run", "--json"]);
    assert!(
        report.stdout.contains("stale/session-unknown"),
        "{}",
        report.stdout
    );
    // Restore and the plain reclaim refuse it too (exit 3).
    let out = w.ckpt(&["ws", "reclaim", "w1", "--dry-run", "--json"]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("ws/cannot-tell"), "{}", out.stdout);
    // `--undo` keeps the workspace and the session, and says how to clear it.
    let kept = w.ckpt(&["ws", "release", "w1", "--undo"]);
    assert_eq!(kept.code, 0, "{}{}", kept.stdout, kept.stderr);
    assert!(kept.stdout.contains("is kept"), "{}", kept.stdout);
    assert!(session_of(&w, "w1").is_some());
    assert!(released_at(&w, "w1").is_none());
    let said = w.ckpt(&["ws", "release", "w1", "--json"]);
    assert_eq!(said.code, 0, "{}{}", said.stdout, said.stderr);
    assert_eq!(text(&said.json(), &["session_cleared"]), "job:0123456789ab");
    assert!(session_of(&w, "w1").is_none());
    assert!(released_at(&w, "w1").is_some());
    // The message says what was cleared.
    edit_record(&w, "w1", |r| r.set("session", session(&runner, &earlier)));
    let said = w.ckpt(&["ws", "release", "w1"]);
    assert!(
        said.stdout.contains("in an earlier boot of this machine")
            && said.stdout.contains("cleared on your say-so"),
        "{}",
        said.stdout
    );
    assert!(session_of(&w, "w1").is_none());

    // Another installation: cannot tell, and `ws release` leaves it.
    let there = format!("11111111-2222-4333-8444-555555555555/{id}");
    edit_record(&w, "w1", |r| r.set("session", session(&runner, &there)));
    let list = w.ckpt(&["ws", "list"]);
    assert!(
        list.stdout.contains("another Windows installation"),
        "{}",
        list.stdout
    );
    assert_eq!(w.ckpt(&["ws", "release", "w1"]).code, 0);
    assert!(session_of(&w, "w1").is_some());
    let out = w.ckpt(&["ws", "run", "w1", "--", "cmd", "/c", "exit", "0"]);
    assert!(out.stderr.contains("ws/cannot-tell"), "{}", out.stderr);
}

/// PR 8's note: a `creating` workspace is refused as not ready; a session
/// there would have nothing to release.
#[test]
fn a_workspace_being_created_is_not_run() {
    let w = World::new("run-creating");
    let out = w.ckpt_crash("ws-new:intent-recorded", &["ws", "new", "w2"]);
    assert!(
        out.stdout.contains("CRASH-POINT"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_eq!(
        text(&JsonValue::Object(record(&w, "w2")), &["state"]),
        "creating"
    );
    let out = w.ckpt(&["ws", "run", "w2", "--", "cmd", "/c", "exit", "0"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("creating"), "{}", out.stderr);
    assert!(session_of(&w, "w2").is_none());
}

/// A run is live: an ordinary reclaim refuses it even when nothing of the
/// run is in the tree, a stale one skips it, and after a reclaim a restore
/// refuses a live session too.
#[test]
fn reclaim_and_restore_refuse_while_a_run_is_live() {
    let w = world("run-reclaim");
    assert_eq!(w.ckpt(&["save", "-m", "project"]).code, 0);
    let tree = w.ws("w1");
    let mut strays = Strays(Vec::new());
    let at = strays.at(&w.base, "agent");
    // The agent leaves the tree: no handle of the run is in it.
    let words = agent("sleep", &at, &["away"]);
    let runner = started(&w, &run_args("w1", &[], &words), 0);
    pid_at(&at);
    let dry = w.ckpt(&[
        "ws",
        "reclaim",
        "w1",
        "--dry-run",
        "--keep-branch",
        "--json",
    ]);
    let plan = dry.json();
    let codes: Vec<&str> = support::get(&plan, &["blockers"])
        .as_array()
        .unwrap()
        .iter()
        .map(|b| text(b, &["code"]))
        .collect();
    assert_eq!(codes, ["ws/session-active"], "{}", dry.stdout);
    let out = w.ckpt(&["ws", "reclaim", "w1", "--yes", "--keep-branch", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&out.json(), &["code"]), "ws/session-active");
    assert!(tree.join(".checkpoint-workspace").exists());
    let report = w.ckpt(&["ws", "reclaim", "--stale", "--dry-run", "--json"]);
    assert!(
        report.stdout.contains("stale/in-session"),
        "{}",
        report.stdout
    );
    std::fs::write(stop_file(&at), "").unwrap();
    assert_eq!(finished(runner).code, 0);

    // Reclaimed, with a session of a live runner (this test) on record.
    let out = w.ckpt(&["ws", "reclaim", "w1", "--yes", "--keep-branch"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    edit_record(&w, "w1", |r| {
        r.set("session", session(&this_runner(), &this_boot()))
    });
    let out = w.ckpt(&["ws", "restore", "w1", "--yes", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("ws/session-active"), "{}", out.stdout);
    assert!(!tree.exists());
}

/// A released workspace whose run is live is not recycled.
#[test]
fn recycle_refuses_while_a_run_is_live() {
    let (w, _c1, c2) = recycle::setup("run-recycle");
    let mut strays = Strays(Vec::new());
    let at = strays.at(&w.base, "agent");
    let words = agent("sleep", &at, &["away"]);
    let runner = started(&w, &run_args("agent-1", &[], &words), 0);
    pid_at(&at);
    // Released during the run, as an agent might say it is done.
    assert_eq!(w.ckpt(&["ws", "release", "agent-1"]).code, 0);
    let out = recycle::ck(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--rev",
            &c2,
        ],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        format!("{}{}", out.stdout, out.stderr).contains("ws/session-active"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    std::fs::write(stop_file(&at), "").unwrap();
    assert_eq!(finished(runner).code, 0);
    assert_eq!(recycle::state_of(&w, "agent-2"), "absent");
}

/// Re-check of 99e087ee, finding 1: a run killed, its session ended on
/// record, then reclaimed. The reclaim clears the session it judged ended in
/// the same update, so the reclaimed record keeps none (schema 1): after any
/// restart there is no earlier boot's session to read as cannot-tell, and a
/// restore is not refused for one that `ws release` could not clear.
#[test]
fn a_reclaim_leaves_no_session_on_the_record_to_wedge_a_restore() {
    let w = world("run-reclaim-ended");
    assert_eq!(w.ckpt(&["save", "-m", "project"]).code, 0);
    let mut strays = Strays(Vec::new());
    let at = strays.at(&w.base, "agent");
    let words = agent("sleep", &at, &["away"]);
    let mut runner = started(&w, &run_args("w1", &[], &words), 0);
    let child = pid_at(&at);
    runner.kill().unwrap();
    runner.wait().unwrap();
    gone(child);
    assert!(session_of(&w, "w1").is_some(), "the killed run's session");
    let schema = |w: &World| record(w, "w1").get("schema").and_then(JsonValue::as_int);
    assert_eq!(schema(&w), Some(3));

    let out = w.ckpt(&["ws", "reclaim", "w1", "--yes", "--keep-branch"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let reclaimed = record(&w, "w1");
    assert_eq!(
        text(&JsonValue::Object(reclaimed.clone()), &["state"]),
        "reclaimed"
    );
    assert!(reclaimed.get("session").is_none(), "{reclaimed:?}");
    assert_eq!(schema(&w), Some(1));

    let out = w.ckpt(&["ws", "restore", "w1", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(w.ws("w1").join(".checkpoint-workspace").exists());
}
