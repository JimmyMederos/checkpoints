//! One reclaim of a workspace at a time (issue #61, docs/HAZARDS.md H170):
//! a second `ws reclaim`, a stale run or a `--move-back` that meets a
//! running reclaim refuses `ws/busy` and changes nothing, and the running
//! one completes. Proven through the compiled binary at the reclaim's pause
//! seams.
//!
//! Linux and Windows.
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ws_sandbox::{get, json, snapshot, text, Sandbox};

const PAUSE_BEFORE_RENAME: &str = "ws-reclaim:intent-recorded-before-rename";
const PAUSE_LOCKED: &str = "ws-reclaim:locked-before-plan";

/// The pause register law, with `ws_reclaim_safety.rs`: that suite arms the
/// first three declared `ws reclaim` pause points, this one the fourth, and
/// `ws_copied_project.rs` the last.
#[test]
fn the_lock_seam_is_the_fourth_declared_ws_reclaim_pause_point() {
    assert_eq!(
        &checkpoint_format::seam::WS_PAUSE_POINTS[3..4],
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
    ckpt_paused_with(sb, args, &[], pause, during)
}

/// [`ckpt_paused_at`], with more in its environment.
fn ckpt_paused_with(
    sb: &Sandbox,
    args: &[&str],
    env: &[(&str, &str)],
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
        .envs(env.iter().copied())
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
    // Windows needs no sudo, and takes the flag.
    if cfg!(windows) {
        return true;
    }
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

/// A saved Git project with a worktree beside it that `ws adopt` marked and
/// `ckpt protect` knows, released: its id and its folder.
#[cfg(target_os = "linux")]
fn protected_and_released(sb: &Sandbox) -> (String, std::path::PathBuf) {
    let git = ws_sandbox::git;
    let (project, tree) = (sb.project(), sb.ws_dir().join("alpha"));
    git(&project, &["init", "-q", "-b", "main"]);
    git(&project, &["add", "README.md"]);
    git(&project, &["commit", "-q", "-m", "one"]);
    let at = tree.to_str().unwrap();
    git(&project, &["worktree", "add", "-q", at, "-b", "alpha"]);
    // A stale reclaim takes no commit that is nowhere else.
    let origin = sb.0.join("origin");
    git(
        &project,
        &["init", "-q", "--bare", origin.to_str().unwrap()],
    );
    git(
        &project,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&project, &["push", "-q", "origin", "main"]);
    let id = sb.adopt(&tree);
    let run = sb.ckpt(&["protect", "--run"]);
    assert_eq!(run.code, 0, "{}{}", run.stdout, run.stderr);
    assert_eq!(sb.ckpt(&["ws", "release", "alpha"]).code, 0);
    (id, tree)
}

#[cfg(target_os = "linux")]
fn row_of_alpha(out: &ws_sandbox::Out) -> (String, String) {
    let doc = json(out);
    let rows = get(&doc, &["worktrees"]).as_array().unwrap();
    let [row] = rows else {
        panic!("{}", out.stdout);
    };
    let reason = get(row, &["reason"]).as_str().unwrap_or_default();
    (text(row, &["state"]).to_string(), reason.to_string())
}

/// `ckpt protect` leaves a worktree to the reclaim that has it: a save would
/// move the head under it, and a file that is held open reads as "in use".
#[cfg(target_os = "linux")]
#[test]
fn a_protect_run_leaves_a_worktree_to_the_reclaim_that_has_it() {
    let sb = Sandbox::new("protect-busy");
    let (id, tree) = protected_and_released(&sb);
    fs::write(tree.join("late"), "x").unwrap();
    let out = reclaim_paused_at(&sb, "alpha", PAUSE_LOCKED, || {
        let before = (sb.record(&id), sb.head(&id));
        for args in [
            &["protect", "--run", "--json"][..],
            &["protect", "status", "--json"],
        ] {
            let (state, why) = row_of_alpha(&sb.ckpt(args));
            assert_eq!(state, "left_alone", "{args:?}: {why}");
        }
        assert_eq!((sb.record(&id), sb.head(&id)), before);
    });
    assert!(text(&sb.record(&id), &["released_at"]).len() > 1);
    assert!(!out.stderr.contains("ws/busy"), "{}", out.stderr);
}

/// A reclaim by name takes one that nobody released too.
#[cfg(target_os = "linux")]
#[test]
fn a_look_leaves_a_worktree_that_nobody_released_to_its_reclaim() {
    let sb = Sandbox::new("status-busy");
    protected_and_released(&sb);
    assert_eq!(sb.ckpt(&["ws", "release", "alpha", "--undo"]).code, 0);
    let status = ["protect", "status", "--json"];
    assert_eq!(row_of_alpha(&sb.ckpt(&status)).0, "protected");
    reclaim_paused_at(&sb, "alpha", PAUSE_LOCKED, || {
        let (state, why) = row_of_alpha(&sb.ckpt(&status));
        assert_eq!(state, "left_alone", "{why}");
    });
}

/// And the other way round: a reclaim waits for its turn, and the release
/// stands.
#[cfg(target_os = "linux")]
#[test]
fn a_reclaim_while_a_protect_run_saves_is_busy_and_the_release_stands() {
    let sb = Sandbox::new("protect-saves");
    let (id, tree) = protected_and_released(&sb);
    fs::write(tree.join("late"), "x").unwrap();
    let released = text(&sb.record(&id), &["released_at"]).to_string();
    let run = ["protect", "--run", "--json"];
    let out = ckpt_paused_at(&sb, &run, "save:captured-before-lock", || {
        let args = ["ws", "reclaim", "alpha", "--yes", "--keep-branch", "--json"];
        refused_busy_changing_nothing(&sb, &id, &tree, &args);
        if sudo_ok("a stale reclaim beside a run") {
            let stale = [
                "ws",
                "reclaim",
                "--stale",
                "--yes",
                "--released-only",
                "--sudo-scan",
            ];
            sb.ckpt(&stale);
        }
        assert_eq!(text(&sb.record(&id), &["released_at"]), released);
        assert!(tree.join("late").exists());
    });
    assert_eq!(row_of_alpha(&out).0, "protected", "{}", out.stdout);
    let record = sb.record(&id);
    assert_eq!(text(&record, &["state"]), "ready");
    assert_eq!(text(&record, &["released_at"]), released);
}

/// A run and a `ws save` that read the files at different times: the head ends with
/// the newer ones, whichever of the two comes to store its own last.
#[cfg(target_os = "linux")]
#[test]
fn of_a_run_and_a_save_by_hand_the_newer_files_are_the_last() {
    let run = &["protect", "--run", "--json"][..];
    let hand = &["ws", "save", "alpha", "--json"][..];
    for (slow, quick) in [(run, hand), (hand, run)] {
        let sb = Sandbox::new("protect-beside");
        let (id, tree) = protected_and_released(&sb);
        fs::write(tree.join("work"), "old").unwrap();
        let out = ckpt_paused_at(&sb, slow, "save:captured-before-lock", || {
            fs::write(tree.join("work"), "new").unwrap();
            let out = sb.ckpt(quick);
            assert_eq!(out.code, 0, "{quick:?}: {}{}", out.stdout, out.stderr);
        });
        assert_eq!(out.code, 0, "{slow:?}: {}{}", out.stdout, out.stderr);
        let back = sb.0.join("back");
        let out = sb.ckpt(&["materialize", &id, back.to_str().unwrap()]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert_eq!(
            fs::read_to_string(back.join("work")).unwrap(),
            "new",
            "{slow:?}"
        );
    }
}

/// A `ws save` that read the files before a reclaim had the workspace does not
/// move the head after it: that is the rescue of what was deleted.
#[test]
fn a_save_that_a_reclaim_overtook_leaves_the_rescue_alone() {
    let sb = Sandbox::new("save-overtaken");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let work = tree.join("src/lib.rs");
    let saved = fs::read_to_string(&work).unwrap();
    assert_eq!(sb.ckpt(&["ws", "save", "alpha"]).code, 0);
    fs::write(&work, "for a moment").unwrap();
    let mut rescue = None;
    let save = ["ws", "save", "alpha", "--json"];
    let out = ckpt_paused_at(&sb, &save, "save:captured-before-lock", || {
        fs::write(&work, saved).unwrap();
        let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        rescue = sb.head(&id);
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&json(&out), &["code"]), "ws/not-ready");
    assert_eq!(sb.head(&id), rescue);
}

/// A reclaim that read the files before a `ws save` stored newer ones does not
/// put the older ones on top: killed there, the head has the newer ones.
#[test]
fn a_reclaim_does_not_store_older_files_over_a_save() {
    let sb = Sandbox::new("reclaim-older");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let work = tree.join("src/lib.rs");
    fs::write(&work, "old").unwrap();
    let reclaim = ["ws", "reclaim", "alpha", "--yes", "--json"];
    let crash = [
        ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
        ("CHECKPOINT_CRASH_AT", "ws-reclaim:rescue-saved-unverified"),
    ];
    let at = "save:captured-before-lock";
    let out = ckpt_paused_with(&sb, &reclaim, &crash, at, || {
        fs::write(&work, "new").unwrap();
        let out = sb.ckpt(&["ws", "save", "alpha"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    });
    assert!(out.stdout.contains("CRASH-POINT"), "{}", out.stderr);
    let held = sb.restored(&id, &sb.0.join("back"));
    assert!(held.contains(&("src/lib.rs".into(), "new".into())));
}

/// The record of a worktree that Git moved is not changed under a reclaim.
#[cfg(target_os = "linux")]
#[test]
fn a_protect_run_does_not_follow_a_moved_worktree_that_a_reclaim_has() {
    let sb = Sandbox::new("protect-moved");
    let (id, tree) = protected_and_released(&sb);
    let away = sb.ws_dir().join("away");
    reclaim_paused_at(&sb, "alpha", PAUSE_LOCKED, || {
        let paths = [tree.to_str().unwrap(), away.to_str().unwrap()];
        ws_sandbox::git(&sb.project(), &["worktree", "move", paths[0], paths[1]]);
        let before = sb.record(&id);
        let (state, why) = row_of_alpha(&sb.ckpt(&["protect", "--run", "--json"]));
        assert_eq!(state, "left_alone", "{why}");
        assert_eq!(sb.record(&id), before);
    });
    let (state, why) = row_of_alpha(&sb.ckpt(&["protect", "--run", "--json"]));
    assert_eq!(state, "protected", "{why}");
}

/// Judged as it was: what was saved of it since says that somebody worked in it.
#[cfg(target_os = "linux")]
#[test]
fn a_stale_run_skips_what_a_protect_run_saved_after_it_was_judged() {
    if !sudo_ok("a_stale_run_skips_what_a_protect_run_saved_after_it_was_judged") {
        return;
    }
    let sb = Sandbox::new("protect-judged");
    let (_, first) = protected_and_released(&sb);
    let second = sb.ws_dir().join("beta");
    let at = second.to_str().unwrap();
    ws_sandbox::git(&sb.project(), &["worktree", "add", "-q", at, "-b", "beta"]);
    let beta = sb.adopt(&second);
    assert_eq!(sb.ckpt(&["protect", "--run"]).code, 0);
    assert_eq!(sb.ckpt(&["ws", "release", "beta"]).code, 0);
    let args = [
        "ws",
        "reclaim",
        "--stale",
        "--yes",
        "--idle",
        "0s",
        "--sudo-scan",
        "--json",
    ];
    // While the run is at the first one, the second is judged already.
    let out = ckpt_paused_at(&sb, &args, PAUSE_BEFORE_RENAME, || {
        fs::write(second.join("late"), "x").unwrap();
        let run = sb.ckpt(&["protect", "--run", "--path", at]);
        assert_eq!(run.code, 0, "{}{}", run.stdout, run.stderr);
    });
    let doc = json(&out);
    let rows = get(&doc, &["actions"]).as_array().unwrap();
    let row = rows.iter().find(|a| text(a, &["workspace"]) == "beta");
    let row = row.unwrap_or_else(|| panic!("beta was judged a candidate: {}", out.stdout));
    assert_eq!(text(row, &["code"]), "ws/stale-changed", "{}", out.stdout);
    assert_eq!(text(&sb.record(&beta), &["state"]), "ready");
    assert!(second.join("late").exists() && !first.exists());
}
