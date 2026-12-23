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

#[path = "windows_common/finish.rs"]
mod finish;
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
/// The first two stop before the delete began: the tree can still come back.
const PURGE: [&str; 7] = [
    "ws-reclaim:trash-verified-rescue-unstamped",
    "ws-reclaim:deleting-recorded-nothing-deleted",
    "ws-reclaim:delete-started-rescue-unstamped",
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
        assert!(self.sb.stamped(&self.id), "{seam}");
        assert!(!self.tree.exists() && self.trashed().is_none(), "{seam}");
        assert!(!self.main.join(".git/worktrees/wt1").exists(), "{seam}");
        self.rescue_is_whole(seam);
    }

    /// `--move-back` returns it, as a workspace like any other.
    fn returned(&self, seam: &str) {
        self.sb.stamp_as_0_1_1(&self.id);
        // Its saves are not a rescue that grows old, in the trash or back.
        assert!(!self.sb.gc_closes(&self.id, 60), "{seam}");
        let out = self.move_back();
        assert_eq!(out.code, 0, "{seam}: {}{}", out.stdout, out.stderr);
        self.whole(true, seam);
        assert_eq!(self.state(), "ready", "{seam}");
        assert!(!self.sb.gc_closes(&self.id, 60), "{seam}");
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

    /// The tree is at its path again, and the record still says `quarantined`.
    fn move_back_killed(&self) {
        self.quarantined();
        self.killed(MOVE_BACK, &["ws", "reclaim", "wt1", "--move-back"]);
        self.whole(true, MOVE_BACK);
        assert_eq!(self.state(), "quarantined");
    }

    fn record_file(&self) -> PathBuf {
        let records = self.sb.store().join("workspaces");
        records.join(format!("{}.json", self.id))
    }

    /// `--move-back` refuses and changes nothing, in the record or in `tree`.
    fn refuses_to_call_it_back(&self, tree: &Path, why: &str) {
        let record = fs::read(self.record_file()).unwrap();
        let before = files_under(tree);
        let out = self.move_back();
        assert_eq!(out.code, 1, "{why}: {}{}", out.stdout, out.stderr);
        let refusal = json(&out);
        assert_eq!(text(&refusal, &["code"]), "ws/move-back-failed", "{why}");
        let said = text(&refusal, &["message"]);
        assert!(said.contains(why), "{why}: {said}");
        assert_eq!(fs::read(self.record_file()).unwrap(), record, "{why}");
        assert_eq!(files_under(tree), before, "{why}");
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
        let whole = PURGE[..2].contains(&seam);
        if whole {
            w.whole(false, seam);
            assert!(!w.sb.stamped(&w.id), "{seam}");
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
            // `ws restore` names what finishes it, not what was just refused.
            let restore = w.sb.ckpt(&["ws", "restore", "wt1"]);
            assert_eq!(restore.code, 1, "{seam}: {}", restore.stdout);
            let said = restore.stderr;
            assert!(!said.contains("--move-back"), "{seam}: {said}");
            assert!(said.contains("ws/restore-reclaim-unfinished"), "{said}");
            assert_eq!(w.trashed().map(|tree| files_under(&tree)), left, "{seam}");
            w.swept(seam);
        }
    }
}

/// The tree is back and the record does not say so yet. No stale run deletes
/// it or moves it, and `--move-back` finishes what it began: at once, after a
/// stale run in between (which holds it), and after the trash area went with
/// another reclaim's last tree.
fn a_move_back_killed() {
    for (sweep_between, trash_gone) in [(false, false), (true, false), (false, true), (true, true)]
    {
        let w = World::new("stale-kill-b");
        w.move_back_killed();
        if trash_gone {
            fs::remove_dir(w.sb.ws_dir().join(".ckpt-trash")).unwrap();
        }
        if sweep_between {
            w.sweep(|| w.sb.ckpt(&sweep()));
            w.whole(true, MOVE_BACK);
            assert_eq!(w.state(), "held", "no trash area: {trash_gone}");
        }
        w.returned(MOVE_BACK);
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

/// Two workspaces share a trash area, and the one whose tree is back by a
/// `--move-back` that was killed, or was never moved, finds it gone: the purge
/// of the other removed it.
#[test]
fn another_workspaces_purge_leaves_the_way_back_open() {
    if !can_sweep() {
        return;
    }
    let w = World::new("stale-kill-sibling");
    w.move_back_killed();
    let trash = w.sb.ws_dir().join(".ckpt-trash");
    assert!(trash.exists());
    let other_id = w.sb.adopt(&w.sb.tree("other"));
    let state = |id: &str| text(&w.sb.record(id), &["state"]).to_string();
    for _ in 0..3 {
        if state(&other_id) != "reclaimed" {
            w.sweep(|| w.sb.ckpt(&sweep()));
        }
    }
    assert_eq!(state(&other_id), "reclaimed");
    assert!(!trash.exists(), "the last tree was in it");
    w.whole(true, MOVE_BACK);
    w.returned(MOVE_BACK);

    let seam = "ws-reclaim:intent-recorded-tree-in-place";
    let w = World::new("stale-kill-sibling-2");
    w.killed(seam, &sweep());
    fs::remove_dir(w.sb.ws_dir().join(".ckpt-trash")).unwrap();
    w.returned(seam);
    let w = World::new("stale-kill-sibling-3");
    w.killed(seam, &sweep());
    fs::remove_dir(w.sb.ws_dir().join(".ckpt-trash")).unwrap();
    w.swept(seam);
}

/// The number of a folder that is gone is given to another one, so the number
/// alone is no proof; nor is the marker, which a copy has too. What is at the
/// path must have both.
#[test]
fn another_folder_at_the_path_is_not_taken_for_the_tree() {
    if !can_sweep() {
        return;
    }
    let w = World::new("stale-other-folder");
    w.move_back_killed();
    let aside = w.sb.0.join("aside");
    fs::rename(&w.tree, &aside).unwrap();
    let not_it = "is not the tree that was quarantined";
    // Nothing at all.
    w.refuses_to_call_it_back(&aside, "its tree could not be found at");
    // A copy, with the marker.
    ws_sandbox::write(&w.tree, "src/main.rs", "mine\n");
    let marker = ".checkpoint-workspace";
    fs::copy(aside.join(marker), w.tree.join(marker)).unwrap();
    w.refuses_to_call_it_back(&w.tree, not_it);
    // Another folder, with the recorded number.
    fs::remove_file(w.tree.join(marker)).unwrap();
    let record = fs::read_to_string(w.record_file()).unwrap();
    let number = |dir: &Path| {
        let id = checkpoint_fs::PlatformRootedDir::open(dir)
            .unwrap()
            .identity();
        format!("{}:{}", id.device, id.inode)
    };
    let (was, now) = (number(&aside), number(&w.tree));
    assert!(record.contains(&was), "{record}");
    fs::write(w.record_file(), record.replace(&was, &now)).unwrap();
    w.refuses_to_call_it_back(&w.tree, not_it);
    // And with a marker of another workspace.
    let other = World::new("stale-other-marker");
    fs::copy(other.tree.join(marker), w.tree.join(marker)).unwrap();
    w.refuses_to_call_it_back(&w.tree, not_it);

    fs::remove_dir_all(&w.tree).unwrap();
    fs::rename(&aside, &w.tree).unwrap();
    fs::write(w.record_file(), record).unwrap();
    w.returned(MOVE_BACK);
}

/// A link at the path, or on the way to it, that leads to the tree itself.
#[test]
fn a_link_at_the_path_is_not_taken_for_the_tree() {
    if !can_sweep() {
        return;
    }
    let w = World::new("stale-link-at-path");
    w.move_back_killed();
    let leads = "which is not the tree that was quarantined";
    for linked in [w.tree.clone(), w.sb.ws_dir()] {
        let aside = w.sb.0.join("aside");
        fs::rename(&linked, &aside).unwrap();
        ws_sandbox::link_dir(&aside, &linked);
        w.refuses_to_call_it_back(&aside, leads);
        ws_sandbox::unlink_dir(&linked);
        fs::rename(&aside, &linked).unwrap();
    }
    w.returned(MOVE_BACK);
}

/// A restore into the tree that was interrupted has its record at this path:
/// the workspace is not called ready over it.
#[test]
fn an_unfinished_restore_into_the_tree_keeps_it_from_being_called_back() {
    if !can_sweep() {
        return;
    }
    let w = World::new("stale-restore-in-it");
    w.move_back_killed();
    let seam = "restore:rescued-nothing-deleted";
    let root = w.tree.to_str().unwrap();
    let restore = [
        "restore-files",
        "main",
        "--root",
        root,
        "--accept-different-root",
        "--yes",
        "--confirm-unusual",
    ];
    let out = w.sb.ckpt_crash(seam, &restore);
    assert!(out.stdout.contains(seam), "{}{}", out.stdout, out.stderr);
    let record = fs::read(w.record_file()).unwrap();
    let out = w.move_back();
    let refusal = json(&out);
    assert_eq!(text(&refusal, &["code"]), "ws/restore-interrupted-here");
    assert_eq!(fs::read(w.record_file()).unwrap(), record);
    w.whole(true, MOVE_BACK);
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
        let mut child = Command::new(ws_sandbox::BIN)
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
            let ended = child.try_wait().unwrap();
            if ended.is_some() || Instant::now() > deadline {
                let _ = child.kill();
                let out = child.wait_with_output().unwrap();
                panic!("{seam} never engaged ({ended:?}): {out:?}");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        fs::create_dir(&w.tree).unwrap();
        if !empty {
            fs::write(w.tree.join("theirs.txt"), "somebody else's").unwrap();
        }
        fs::write(&release, b"go\n").unwrap();
        let out = finish::finish(child, Duration::from_secs(120), seam);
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
