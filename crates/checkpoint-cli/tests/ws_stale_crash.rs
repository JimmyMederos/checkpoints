//! Real-process kill proofs for `ckpt ws reclaim --stale` and `--move-back`.
//!
//! The run is killed at every boundary of a quarantine, of a purge and of a
//! move back (`CHECKPOINT_CRASH_AT`). At each the law is the same: the tree is
//! whole, at its path or in the trash area, or the rescue that gives it back
//! is. Then the workspace is taken on from there both ways: the next stale runs
//! finish it, and `--move-back` returns it for as long as nothing of it was
//! deleted.
//!
//! The seams a stale reclaim shares with a named one are declared in
//! `WS_CRASH_POINTS` and proven in `ws_reclaim_crash.rs`; its own are
//! `WS_STALE_CRASH_POINTS`, and what is killed here is asserted equal to both.
//!
//! Linux and Windows.
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use checkpoint_format::JsonValue;
use ws_sandbox::{dirty, files_under, get, git, json, repo, text, with_origin, Sandbox};

const QUARANTINE: [&str; 7] = [
    "ws-reclaim:rescue-saved-unverified",
    "ws-reclaim:rescue-verified-intent-unwritten",
    "ws-reclaim:intent-recorded-tree-in-place",
    "ws-reclaim:renamed-to-trash-unverified",
    "ws-reclaim:quarantine-freeing-nothing-freed",
    "ws-reclaim:quarantine-mid-free",
    "ws-reclaim:quarantine-freed-record-unwritten",
];
/// The first three stop before anything is deleted.
const PURGE: [&str; 7] = [
    "ws-reclaim:trash-verified-rescue-unstamped",
    "ws-reclaim:rescue-stamped-deleting-unrecorded",
    "ws-reclaim:deleting-recorded-nothing-deleted",
    "ws-reclaim:mid-delete",
    "ws-reclaim:contents-deleted-root-standing",
    "ws-reclaim:tree-gone-record-unfinished",
    "ws-reclaim:vcs-cleaned-record-unfinished",
];
const MOVE_BACK: &str = "ws-reclaim:moved-back-record-unwritten";

/// A stale run that acts. On Linux with `--sudo-scan` where `sudo` asks for no
/// password, as in `ws_stale_lifecycle.rs`: some programs do not let
/// themselves be looked at without it, and then no tree is taken.
fn sweep() -> Vec<&'static str> {
    static SUDO: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let sudo = *SUDO.get_or_init(|| {
        let asked = || Command::new("sudo").args(["-n", "true"]).status();
        cfg!(target_os = "linux") && asked().is_ok_and(|status| status.success())
    });
    let mut args = vec![
        "ws", "reclaim", "--stale", "--yes", "--json", "--idle", "0s", "--grace", "0s",
    ];
    args.extend(sudo.then_some("--sudo-scan"));
    args
}

/// A linked Git worktree with work in no commit, and build output.
struct World {
    sb: Sandbox,
    tree: PathBuf,
    id: String,
    /// What every file that a checkpoint is for holds.
    work: Vec<(String, String)>,
    main: PathBuf,
}

/// The files that a checkpoint is for.
fn work_in(tree: &Path) -> Vec<(String, String)> {
    let apart = [".git", ".checkpoint-workspace"];
    files_under(tree)
        .into_iter()
        .filter(|(path, _)| !path.starts_with("target/") && !apart.contains(&path.as_str()))
        .collect()
}

impl World {
    fn new(tag: &str) -> World {
        let sb = Sandbox::new(tag);
        let main = repo(&sb, "main");
        with_origin(&sb, &main, "main");
        let tree = sb.ws_dir().join("wt1");
        let path = tree.to_str().unwrap();
        git(&main, &["worktree", "add", "-q", "-b", "feature", path]);
        git(&tree, &["push", "-q", "origin", "feature"]);
        dirty(&tree);
        ws_sandbox::write(&tree, "target/deep/er/y.o", "object\n");
        let id = sb.adopt(&tree);
        let work = work_in(&tree);
        assert_eq!(work.len(), 4, "{work:?}");
        World {
            sb,
            tree,
            id,
            work,
            main,
        }
    }

    fn state(&self) -> String {
        text(&self.sb.record(&self.id), &["state"]).to_string()
    }

    /// The tree in the trash area, if one is there.
    fn trashed(&self) -> Option<PathBuf> {
        let trash = self.sb.ws_dir().join(".ckpt-trash");
        let mut entries = fs::read_dir(trash).ok()?;
        let first = entries.next()?.unwrap().path();
        assert!(entries.next().is_none(), "two trees in the trash");
        Some(first)
    }

    /// A stale run that acts. On Linux a process that cannot be looked at just
    /// now (one that is starting) makes it leave the tree alone, which the next
    /// run settles.
    fn sweep(&self, run: impl Fn() -> ws_sandbox::Out) -> ws_sandbox::Out {
        let left_alone = |out: &ws_sandbox::Out| {
            !out.stdout.contains("CRASH-POINT") && {
                let doc = json(out);
                let named = |list: &str| {
                    let rows = get(&doc, &[list]).as_array().unwrap().iter();
                    rows.filter_map(|row| row.as_object().unwrap().get("uninspectable"))
                        .any(|named| !named.as_array().unwrap().is_empty())
                };
                cfg!(target_os = "linux") && (named("workspaces") || named("actions"))
            }
        };
        let mut out = run();
        for _ in 0..20 {
            if !left_alone(&out) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
            out = run();
        }
        out
    }

    fn killed(&self, seam: &str, args: &[&str]) {
        let out = if args == sweep() {
            self.sweep(|| self.sb.ckpt_crash(seam, args))
        } else {
            self.sb.ckpt_crash(seam, args)
        };
        assert!(
            out.stdout.contains(&format!("CRASH-POINT {seam}")),
            "{seam}: the child did not die at the seam\n{}{}",
            out.stdout,
            out.stderr
        );
    }

    /// The tree is whole at its path (`true`) or in the trash (`false`).
    fn whole(&self, at_path: bool, seam: &str) {
        let trashed = self.trashed();
        assert_eq!(self.tree.exists(), at_path, "{seam}");
        assert_eq!(trashed.is_some(), !at_path, "{seam}");
        let tree = trashed.as_ref().unwrap_or(&self.tree);
        assert_eq!(work_in(tree), self.work, "{seam}");
        assert!(tree.join(".git").exists(), "{seam}");
    }

    fn rescue_is_whole(&self, seam: &str) {
        let back = self.sb.0.join("back");
        let _ = fs::remove_dir_all(&back);
        assert_eq!(self.sb.restored(&self.id, &back), self.work, "{seam}");
    }

    /// The next stale runs take it all the way.
    fn swept(&self, seam: &str) {
        for _ in 0..2 {
            if self.state() == "reclaimed" {
                break;
            }
            let out = self.sweep(|| self.sb.ckpt(&sweep()));
            assert_eq!(out.code, 0, "{seam}: {}{}", out.stdout, out.stderr);
        }
        assert_eq!(self.state(), "reclaimed", "{seam}");
        assert!(!self.tree.exists() && self.trashed().is_none(), "{seam}");
        assert!(!self.main.join(".git/worktrees/wt1").exists(), "{seam}");
        self.rescue_is_whole(seam);
    }

    /// `--move-back` returns it, as a workspace like any other.
    fn returned(&self, seam: &str) {
        let out = self.move_back();
        assert_eq!(out.code, 0, "{seam}: {}{}", out.stdout, out.stderr);
        self.whole(true, seam);
        assert_eq!(self.state(), "ready", "{seam}");
        let admin = self.main.join(".git/worktrees/wt1");
        assert!(admin.exists() && !admin.join("locked").exists(), "{seam}");
        let status = git(&self.tree, &["status", "--porcelain"]);
        assert!(status.contains("src/main.rs"), "{seam}: {status}");
        self.swept(seam);
    }

    fn move_back(&self) -> ws_sandbox::Out {
        self.sb
            .ckpt(&["ws", "reclaim", "wt1", "--move-back", "--json"])
    }

    fn quarantined(&self) {
        let out = self.sweep(|| self.sb.ckpt(&sweep()));
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert_eq!(self.state(), "quarantined", "{}", out.stdout);
    }
}

/// Linux takes no tree while a process of this user does not let itself be
/// looked at, as some programs do not.
fn can_sweep() -> bool {
    if !ws_sandbox::git_available() {
        eprintln!("SKIPPED: needs git");
        return false;
    }
    let w = World::new("stale-kill-probe");
    let out = w.sweep(|| w.sb.ckpt(&sweep()));
    if cfg!(windows) || w.state() == "quarantined" {
        return true;
    }
    let doc = json(&out);
    let unread = get(&doc, &["workspaces"]).as_array().unwrap()[0].clone();
    assert!(
        !get(&unread, &["uninspectable"])
            .as_array()
            .unwrap()
            .is_empty(),
        "{}",
        out.stdout
    );
    eprintln!("SKIPPED: a process here does not let itself be looked at");
    false
}

fn a_quarantine_killed_at(seam: &str) {
    for back in [false, true] {
        let w = World::new("stale-kill-q");
        w.killed(seam, &sweep());
        let moved = QUARANTINE[3..].contains(&seam);
        w.whole(!moved, seam);
        let begun = QUARANTINE[2..].contains(&seam);
        let state = if begun { "reclaiming" } else { "ready" };
        assert_eq!(w.state(), state, "{seam}");
        if !back {
            w.swept(seam);
        } else if begun {
            w.returned(seam);
        } else {
            let out = w.move_back();
            let refusal = json(&out);
            assert_eq!(text(&refusal, &["code"]), "ws/not-quarantined", "{seam}");
            w.whole(true, seam);
        }
    }
}

fn a_purge_killed_at(seam: &str) {
    for back in [false, true] {
        let w = World::new("stale-kill-p");
        w.quarantined();
        w.killed(seam, &sweep());
        assert_eq!(w.state(), "reclaiming", "{seam}");
        let whole = PURGE[..3].contains(&seam);
        if whole {
            w.whole(false, seam);
        }
        w.rescue_is_whole(seam);
        if !back {
            w.swept(seam);
        } else if whole {
            w.returned(seam);
        } else {
            let left = w.trashed().map(|tree| files_under(&tree));
            let out = w.move_back();
            assert_eq!(out.code, 1, "{seam}: {}{}", out.stdout, out.stderr);
            assert!(!w.tree.exists(), "{seam}: part of a tree was returned");
            assert_eq!(w.trashed().map(|tree| files_under(&tree)), left, "{seam}");
            w.swept(seam);
        }
    }
}

/// The tree is back and the record does not say so yet. No stale run deletes
/// it or moves it. Windows also finishes the move back; on Linux that is
/// refused, with the tree whole at its path.
fn a_move_back_killed() {
    let w = World::new("stale-kill-b");
    w.quarantined();
    w.killed(MOVE_BACK, &["ws", "reclaim", "wt1", "--move-back"]);
    w.whole(true, MOVE_BACK);
    assert_eq!(w.state(), "quarantined");
    if cfg!(windows) {
        w.returned(MOVE_BACK);
        // And with a stale run in between.
        let w = World::new("stale-kill-b2");
        w.quarantined();
        w.killed(MOVE_BACK, &["ws", "reclaim", "wt1", "--move-back"]);
        w.sb.ckpt(&sweep());
        w.whole(true, MOVE_BACK);
        w.returned(MOVE_BACK);
        return;
    }
    for _ in 0..2 {
        w.sb.ckpt(&sweep());
        w.whole(true, MOVE_BACK);
        let out = w.move_back();
        assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
        assert_eq!(text(&json(&out), &["code"]), "ws/move-back-failed");
        w.whole(true, MOVE_BACK);
    }
}

#[test]
fn every_seam_of_a_stale_reclaim_is_killed_and_recovered() {
    if !can_sweep() {
        return;
    }
    for seam in QUARANTINE {
        eprintln!("== quarantine {seam}");
        a_quarantine_killed_at(seam);
    }
    for seam in PURGE {
        eprintln!("== purge {seam}");
        a_purge_killed_at(seam);
    }
    eprintln!("== {MOVE_BACK}");
    a_move_back_killed();

    let mut executed = [&QUARANTINE[..], &PURGE[..], &[MOVE_BACK]].concat();
    executed.sort_unstable();
    let shared = checkpoint_store::seam::WS_CRASH_POINTS
        .iter()
        .filter(|seam| seam.starts_with("ws-reclaim:"));
    let own = checkpoint_store::seam::WS_STALE_CRASH_POINTS;
    let mut declared: Vec<&str> = shared.chain(own).copied().collect();
    declared.sort_unstable();
    assert_eq!(executed, declared);
}

/// Something that appears at the path at the last moment, after every look, is
/// not replaced by the move: the tree stays in the trash.
#[test]
fn a_path_taken_at_the_last_moment_is_not_replaced() {
    if !can_sweep() {
        return;
    }
    let seam = "ws-reclaim:move-back-before-rename";
    assert!(checkpoint_format::seam::WS_STALE_PAUSE_POINTS.contains(&seam));
    for empty in [true, false] {
        let w = World::new("stale-late-path");
        w.quarantined();
        let signal = w.sb.0.join("pause.signal");
        let release = w.sb.0.join("pause.release");
        let child = Command::new(ws_sandbox::BIN)
            .current_dir(w.sb.project())
            .args(["ws", "reclaim", "wt1", "--move-back", "--json"])
            .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
            .env("CHECKPOINT_PAUSE_AT", seam)
            .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
            .env("CHECKPOINT_PAUSE_RELEASE", &release)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while !signal.exists() {
            assert!(Instant::now() < deadline, "{seam} never engaged");
            std::thread::sleep(Duration::from_millis(5));
        }
        fs::create_dir(&w.tree).unwrap();
        if !empty {
            fs::write(w.tree.join("theirs.txt"), "somebody else's").unwrap();
        }
        fs::write(&release, b"go\n").unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let refusal: JsonValue =
            checkpoint_format::parse_json(&String::from_utf8_lossy(&out.stdout)).unwrap();
        assert_eq!(text(&refusal, &["code"]), "ws/move-back-failed");
        assert_eq!(fs::read_dir(&w.tree).unwrap().count(), usize::from(!empty));
        assert_eq!(work_in(&w.trashed().unwrap()), w.work);
        assert_eq!(w.state(), "quarantined");
        fs::remove_dir_all(&w.tree).unwrap();
        w.returned(seam);
    }
}
