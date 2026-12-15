//! One reclaim of a workspace at a time (issue #61, docs/HAZARDS.md H170):
//! a second `ws reclaim`, a stale run or a `--move-back` that meets a
//! running reclaim refuses `ws/busy` and changes nothing, and the running
//! one completes. Proven through the compiled binary at the reclaim's pause
//! seams.
//!
//! Linux and Windows; the `--stale` and `--move-back` cases are Linux only
//! because Windows refuses those flags.
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(not(windows))]
use ws_sandbox::get;
use ws_sandbox::{json, snapshot, text, Sandbox};

const PAUSE_BEFORE_RENAME: &str = "ws-reclaim:intent-recorded-before-rename";
const PAUSE_LOCKED: &str = "ws-reclaim:locked-before-plan";

/// The pause register law, with `ws_reclaim_safety.rs`: that suite arms the
/// first three declared `ws reclaim` pause points, this one the last.
#[test]
fn the_lock_seam_is_the_last_declared_ws_reclaim_pause_point() {
    assert_eq!(
        &checkpoint_format::seam::WS_PAUSE_POINTS[3..],
        &[PAUSE_LOCKED]
    );
    assert!(checkpoint_format::seam::PAUSE_POINTS.contains(&PAUSE_LOCKED));
    assert!(checkpoint_format::seam::WS_PAUSE_POINTS.contains(&PAUSE_BEFORE_RENAME));
}

/// `ws reclaim <workspace> --yes` paused at `pause`; `during` runs while it
/// waits there.
fn reclaim_paused_at(
    sb: &Sandbox,
    workspace: &str,
    pause: &str,
    during: impl FnOnce(),
) -> ws_sandbox::Out {
    ckpt_paused_at(
        sb,
        &["ws", "reclaim", workspace, "--yes", "--json"],
        pause,
        during,
    )
}

/// Any `ckpt` command paused at `pause`; `during` runs while it waits there.
fn ckpt_paused_at(
    sb: &Sandbox,
    args: &[&str],
    pause: &str,
    during: impl FnOnce(),
) -> ws_sandbox::Out {
    let signal =
        sb.0.join(format!("pause-{}.signal", pause.replace([':', '/'], "_")));
    let release =
        sb.0.join(format!("pause-{}.release", pause.replace([':', '/'], "_")));
    let child = Command::new(ws_sandbox::BIN)
        .current_dir(sb.project())
        .args(args)
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", pause)
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ckpt");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !signal.exists() {
        assert!(
            Instant::now() < deadline,
            "the pause seam {pause} never engaged"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    during();
    fs::write(&release, b"go\n").unwrap();
    let output = child.wait_with_output().unwrap();
    ws_sandbox::Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn sudo_ok(test: &str) -> bool {
    let ok = Command::new("sudo")
        .args(["-n", "true"])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("SKIPPED {test}: needs passwordless sudo for --sudo-scan");
    }
    ok
}

/// The entries in the sandbox's trash area (none when it does not exist).
fn trashed(sb: &Sandbox) -> usize {
    fs::read_dir(sb.ws_dir().join(".ckpt-trash")).map_or(0, |entries| entries.count())
}

/// Run `args` while another run holds the workspace, and assert it refused
/// `ws/busy` with the record, the tree and the trash area as they were.
fn refused_busy_changing_nothing(sb: &Sandbox, id: &str, tree: &Path, args: &[&str]) {
    let record = sb.record(id);
    let files = snapshot(tree);
    let trash = trashed(sb);
    let out = sb.ckpt(args);
    assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
    assert_eq!(
        text(&json(&out), &["code"]),
        "ws/busy",
        "{args:?}: {}",
        out.stdout
    );
    assert_eq!(sb.record(id), record, "{args:?} changed the record");
    assert_eq!(snapshot(tree), files, "{args:?} changed the tree");
    assert_eq!(trashed(sb), trash, "{args:?} changed the trash area");
}

/// The issue #61 reproduction. A second `ws reclaim alpha --yes` started
/// while the first waits between its intent and its rename used to plan
/// `Resume` with the first run's own operation, pass its compare-and-swap as
/// "mine", and finish the reclaim; the first run then failed its rename and
/// rolled the record back to `ready` with the tree gone (no documented way
/// out). Now the second refuses `ws/busy` before it looks, and the first
/// completes as if it had been alone.
#[test]
fn a_second_reclaim_while_the_first_runs_is_busy_and_the_first_completes() {
    let sb = Sandbox::new("reclaim-twice");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let out = reclaim_paused_at(&sb, "alpha", PAUSE_BEFORE_RENAME, || {
        assert_eq!(text(&sb.record(&id), &["state"]), "reclaiming");
        refused_busy_changing_nothing(
            &sb,
            &id,
            &tree,
            &["ws", "reclaim", "alpha", "--yes", "--json"],
        );
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let record = sb.record(&id);
    assert_eq!(text(&record, &["state"]), "reclaimed");
    assert_eq!(text(&record, &["reclaim", "phase"]), "done");
    assert!(!tree.exists(), "the first run deleted the tree");
    // And it comes back: the record names its rescue. (`ws restore` is
    // refused on Windows; `restore-files` reads the same rescue.)
    if cfg!(windows) {
        sb.restored(&id, &tree);
    } else {
        let out = sb.ckpt(&["ws", "restore", "alpha", "--yes", "--json"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    }
    assert_eq!(
        fs::read_to_string(tree.join("docs/notes.md")).unwrap(),
        "uncommitted thoughts\n"
    );
}

/// The lock is taken before the plan: a second reclaim that starts while the
/// first holds it with the record still `ready` refuses too, rather than
/// planning a fresh reclaim of its own beside it.
#[test]
fn a_reclaim_started_before_the_first_plans_is_busy() {
    let sb = Sandbox::new("reclaim-locked");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let out = reclaim_paused_at(&sb, "alpha", PAUSE_LOCKED, || {
        assert_eq!(text(&sb.record(&id), &["state"]), "ready");
        refused_busy_changing_nothing(
            &sb,
            &id,
            &tree,
            &["ws", "reclaim", "alpha", "--yes", "--json"],
        );
        // A look takes no lock and changes nothing.
        let look = sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]);
        assert_eq!(look.code, 0, "{}{}", look.stdout, look.stderr);
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
}

/// `--move-back` while an ordinary reclaim runs: refused `ws/busy` (it took
/// only the stale-run lock, which an ordinary reclaim does not hold), and the
/// reclaim completes.
// Linux: `--move-back` is refused on Windows.
#[cfg(not(windows))]
#[test]
fn a_move_back_while_a_reclaim_runs_is_busy() {
    let sb = Sandbox::new("reclaim-move-back");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let out = reclaim_paused_at(&sb, "alpha", PAUSE_BEFORE_RENAME, || {
        refused_busy_changing_nothing(
            &sb,
            &id,
            &tree,
            &["ws", "reclaim", "alpha", "--move-back", "--json"],
        );
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
}

/// `ws reclaim --stale --yes` meets a candidate an ordinary reclaim holds:
/// its row is refused `ws/busy`, nothing of the workspace changes (its
/// session is not ended, its tree not quarantined), and the reclaim
/// completes.
// Linux: `--stale` is refused on Windows.
#[cfg(not(windows))]
#[test]
fn a_stale_run_refuses_a_candidate_a_reclaim_holds() {
    if !sudo_ok("a_stale_run_refuses_a_candidate_a_reclaim_holds") {
        return;
    }
    let sb = Sandbox::new("reclaim-stale-busy");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let out = reclaim_paused_at(&sb, "alpha", PAUSE_LOCKED, || {
        let record = sb.record(&id);
        let files = snapshot(&tree);
        let stale = sb.ckpt(&[
            "ws",
            "reclaim",
            "--stale",
            "--yes",
            "--sudo-scan",
            "--idle",
            "0s",
            "--json",
        ]);
        assert_eq!(stale.code, 0, "{}{}", stale.stdout, stale.stderr);
        let doc = json(&stale);
        let row = get(&doc, &["actions"])
            .as_array()
            .unwrap()
            .iter()
            .find(|a| text(a, &["workspace"]) == "alpha")
            .unwrap_or_else(|| panic!("alpha was judged a candidate: {}", stale.stdout));
        assert_eq!(text(row, &["action"]), "quarantine");
        assert_eq!(text(row, &["result"]), "refused");
        assert_eq!(text(row, &["code"]), "ws/busy");
        assert_eq!(sb.record(&id), record, "the stale run changed the record");
        assert_eq!(snapshot(&tree), files, "the stale run changed the tree");
        assert_eq!(trashed(&sb), 0);
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
}

/// The other way round: an ordinary reclaim, and a `--move-back`, of a
/// workspace a stale run is quarantining. The reclaim refuses `ws/busy`
/// (before the lock, its plan refused `ws/quarantined`); the move-back meets
/// the stale-run lock first. The quarantine completes.
// Linux: `--stale` is refused on Windows.
#[cfg(not(windows))]
#[test]
fn a_reclaim_of_a_workspace_a_stale_run_is_quarantining_is_busy() {
    if !sudo_ok("a_reclaim_of_a_workspace_a_stale_run_is_quarantining_is_busy") {
        return;
    }
    let sb = Sandbox::new("stale-then-reclaim");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let out = ckpt_paused_at(
        &sb,
        &[
            "ws",
            "reclaim",
            "--stale",
            "--yes",
            "--sudo-scan",
            "--idle",
            "0s",
            "--json",
        ],
        PAUSE_BEFORE_RENAME,
        || {
            assert_eq!(text(&sb.record(&id), &["state"]), "reclaiming");
            refused_busy_changing_nothing(
                &sb,
                &id,
                &tree,
                &["ws", "reclaim", "alpha", "--yes", "--json"],
            );
            let record = sb.record(&id);
            let back = sb.ckpt(&["ws", "reclaim", "alpha", "--move-back", "--json"]);
            assert_eq!(back.code, 1, "{}{}", back.stdout, back.stderr);
            assert_eq!(text(&json(&back), &["code"]), "ws/stale-busy");
            assert_eq!(sb.record(&id), record);
        },
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&sb.record(&id), &["state"]), "quarantined");
}
