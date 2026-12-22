//! Every recycle seam killed and recovered; abandon on each side of the
//! clearing; a continue under another umask.

use super::*;

/// (seam, the tree is still the old one when it fires)
const CASES: &[(&str, bool)] = &[
    ("ws-recycle:intent-recorded", true),
    ("ws-recycle:staged-tree-untouched", true),
    ("ws-recycle:clearing-recorded", true),
    ("ws-recycle:mid-clear", false),
    // Inside the guarded removal: a rescued file moved aside, not unlinked.
    // Windows removes it through the handle that looked at it: no such step.
    #[cfg(unix)]
    ("fs:aside-checked-before-unlink", false),
    ("ws-recycle:cleared-unplaced", false),
    ("ws-recycle:mid-place", false),
    ("ws-recycle:placed-git-unswitched", false),
    ("ws-recycle:config-renewed", false),
    ("ws-recycle:worktree-refs-dropped", false),
    ("ws-recycle:head-moved-index-unwritten", false),
    ("ws-recycle:switched-unmarked", false),
    ("ws-recycle:marked-records-unfinished", false),
    ("ws-recycle:rescue-stamped-records-unfinished", false),
    ("ws-recycle:old-recycled-new-unready", false),
];

/// The previous agent's own Git state, in its worktree (HAZARDS H205).
fn leave_worktree_state(w: &World, ws: &Path) {
    w.git(&w.proj(), &["config", "extensions.worktreeConfig", "true"]);
    w.git(ws, &["config", "--worktree", "user.email", "agent-1@old"]);
    w.git(ws, &["update-ref", "refs/worktree/mine", "HEAD"]);
}

/// Its identity, if it has one of its own, and the refs only it has.
fn worktree_state(w: &World, ws: &Path) -> (String, String) {
    let email = w.git_out(ws, &["config", "--worktree", "--get", "user.email"]);
    let refs = ["for-each-ref", "--format=%(refname)", "refs/worktree"];
    (
        email.stdout.trim().to_string(),
        w.git(ws, &refs).trim().to_string(),
    )
}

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
        leave_worktree_state(&w, &ws);
        let before = snapshot(&ws);
        let built = identity(&ws.join("target/debug/app"));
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
        if *seam == "ws-recycle:intent-recorded" {
            let records = w.records();
            for mode in ["--continue", "--abandon"] {
                let out = ck(
                    &w,
                    &["ws", "new", "agent-2", mode, "--dry-run", "--sudo-scan"],
                );
                assert_eq!(out.code, 2, "{mode}: {}{}", out.stdout, out.stderr);
                assert_eq!(out.code_word(), "cli/usage", "{mode}");
                assert_eq!(w.records(), records, "{mode}");
                assert_eq!(snapshot(&ws), before, "{mode}");
            }
        }
        // The build output is never touched, at any seam.
        assert_eq!(identity(&ws.join("target/debug/app")), built);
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
        // Told once, whichever run it was that dropped them.
        let doc = out.json();
        let notes = support::get(&doc, &["notes"]).as_array().unwrap().iter();
        let told = notes.filter(|n| n.as_str().unwrap().contains("user.email"));
        assert_eq!(told.count(), 1, "{seam}: {}", out.stdout);
        assert_eq!(state_of(&w, "agent-2"), "ready", "{seam}");
        assert_eq!(state_of(&w, "agent-1"), "recycled", "{seam}");
        assert_exact(&w, &ws, &c2, seam);
        assert_eq!(worktree_state(&w, &ws), Default::default(), "{seam}");
        assert_eq!(identity(&ws.join("target/debug/app")), built);
        assert!(!ws.join(".env").exists(), "{seam}");
        let parent = support::names(ws.parent().unwrap());
        assert_eq!(parent, ["slot-01"], "{seam}: nothing left beside the tree");
        assert_rescued(&w, seam);
        executed.push(seam);
    }
    executed.sort_unstable();
    let mut declared: Vec<&str> = checkpoint_store::seam::WS_RECYCLE_CRASH_POINTS.to_vec();
    declared.retain(|seam| cfg!(unix) || *seam != "fs:aside-checked-before-unlink");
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
        leave_worktree_state(&w, &ws);
        let state = worktree_state(&w, &ws);
        let before = snapshot(&ws);
        kill(&w, seam, &c2);
        let out = ck(&w, &["ws", "new", "agent-2", "--abandon"]);
        assert_eq!(out.code, 0, "{seam}: {}{}", out.stdout, out.stderr);
        assert_eq!(snapshot(&ws), before, "{seam}");
        assert_eq!(worktree_state(&w, &ws), state, "{seam}");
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
#[cfg(unix)]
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

/// `--continue` looks who uses the tree before it saves what was written since,
/// not only before it removes anything.
#[cfg(target_os = "linux")]
#[test]
fn a_continue_in_a_tree_in_use_saves_nothing_first() {
    if !sudo_ok("a_continue_in_a_tree_in_use_saves_nothing_first") {
        return;
    }
    let (w, _c1, c2) = setup("continue-in-use");
    let ws = w.ws("agent-1");
    kill(&w, "ws-recycle:mid-clear", &c2);
    write(&ws, "notes/LATE.md", "written since\n");
    let records = w.records();
    let mut holder = std::process::Command::new("sleep")
        .arg("120")
        .current_dir(&ws)
        .spawn()
        .unwrap();
    let args = ["ws", "new", "agent-2", "--continue", "--sudo-scan"];
    let out = ck(&w, &args);
    let _ = holder.kill();
    let _ = holder.wait();
    assert_eq!(out.code_word(), "ws/recycle-in-use", "{}", out.stderr);
    assert_eq!(w.records(), records, "a rescue was recorded");
    let out = ck(&w, &args);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_exact(&w, &ws, &c2, "in use, then not");
}

/// `--abandon` names every reason to look at the tree before it is dropped: a
/// lock file does not hide the ref that alone names a commit.
#[test]
fn an_abandon_names_an_unheld_ref_beside_a_lock_file() {
    if !sudo_ok("an_abandon_names_an_unheld_ref_beside_a_lock_file") {
        return;
    }
    let (w, _c1, c2) = setup("abandon-ref");
    let ws = w.ws("agent-1");
    kill(&w, "ws-recycle:placed-git-unswitched", &c2);
    let commit = ["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "only"];
    let commit = w.git(&ws, &commit);
    w.git(&ws, &["update-ref", "refs/worktree/only", commit.trim()]);
    let admin = w.git(&ws, &["rev-parse", "--absolute-git-dir"]);
    write(Path::new(admin.trim()), "index.lock", "");
    let out = ck(&w, &["ws", "new", "agent-2", "--abandon"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    for said in [
        "index.lock",
        "refs/worktree/only",
        "ckpt locked the worktree",
    ] {
        assert!(out.stdout.contains(said), "{said}: {}", out.stdout);
    }
    // The lock that this abandon put on it is not one to take off first.
    assert!(!out.stdout.contains("is locked"), "{}", out.stdout);
}
