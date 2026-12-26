//! `ckpt ws reclaim --stale --yes`: quarantine, purge, hold and move back
//! (docs/HAZARDS.md, "Agent-box reclaim", Sequence). Every test drives the
//! compiled CLI on real trees.
//!
//! A machine always has processes of the user that do not allow inspection
//! (`ssh-agent`, `systemd --user`), and a stale reclaim never acts on a tree
//! it cannot clear of them, so these tests need `--sudo-scan` and therefore
//! passwordless sudo; without it each one says SKIPPED loudly and passes.
//!
//! On Windows the same cases run without any of that: the flag is taken and
//! does nothing. What Windows does besides is in `ws_stale_windows.rs`.
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

#[cfg(windows)]
#[path = "../../checkpoint-fs/tests/support/holder.rs"]
mod holder;

/// The child's side of [`holder`]: nothing in a normal run.
#[cfg(windows)]
#[test]
fn holder_child() {
    holder::child(|_| unreachable!());
}

use std::fs;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Child;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use checkpoint_format::JsonValue;
use ws_sandbox::{files_under, get, int, json, snapshot, text, Out, Sandbox};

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

/// `ws reclaim --stale --yes --sudo-scan --idle 0s --json` plus `extra`.
fn stale_yes(sb: &Sandbox, extra: &[&str]) -> (Out, JsonValue) {
    let mut args = vec![
        "ws",
        "reclaim",
        "--stale",
        "--yes",
        "--sudo-scan",
        "--idle",
        "0s",
        "--json",
    ];
    args.extend_from_slice(extra);
    let out = sb.ckpt(&args);
    assert!(
        out.code == 0 || out.code == 3,
        "{}{}",
        out.stdout,
        out.stderr
    );
    let doc = json(&out);
    (out, doc)
}

fn action<'a>(doc: &'a JsonValue, name: &str) -> Option<&'a JsonValue> {
    get(doc, &["actions"])
        .as_array()
        .unwrap()
        .iter()
        .find(|a| text(a, &["workspace"]) == name)
}

fn verdict(doc: &JsonValue, name: &str) -> String {
    get(doc, &["workspaces"])
        .as_array()
        .unwrap()
        .iter()
        .find(|w| text(w, &["workspace", "name"]) == name)
        .map(|w| text(w, &["verdict"]).to_string())
        .unwrap_or_default()
}

/// The single tree in the sandbox's trash area.
fn quarantined_tree(sb: &Sandbox) -> PathBuf {
    let trash = sb.ws_dir().join(".ckpt-trash");
    let mut entries: Vec<PathBuf> = fs::read_dir(&trash)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1, "{entries:?}");
    entries.pop().unwrap()
}

/// The project files of `sb.tree(..)` (what a rescue must hold): without
/// the build output, and without the marker (registry metadata, never in a
/// rescue).
fn project_files(tree: &Path) -> Vec<(String, String)> {
    files_under(tree)
        .into_iter()
        .filter(|(path, _)| !path.starts_with("target/") && path != ".checkpoint-workspace")
        .collect()
}

#[cfg(unix)]
struct Running(Child);

#[cfg(unix)]
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A program whose working directory is `dir`, until this is dropped.
#[cfg(unix)]
fn working_in(dir: &Path) -> Running {
    let child = Command::new("sleep").arg("60").current_dir(dir).spawn();
    std::thread::sleep(Duration::from_millis(200));
    Running(child.unwrap())
}

#[cfg(windows)]
fn working_in(dir: &Path) -> holder::Holder {
    holder::Holder::new(holder::Hold::Cwd, dir)
}

#[test]
fn a_stale_tree_is_quarantined_then_purged_and_its_work_comes_back_from_the_rescue() {
    if !sudo_ok("lifecycle") {
        return;
    }
    let sb = Sandbox::new("stale-life");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let project = project_files(&tree);
    assert!(project.iter().any(|(p, _)| p == "docs/notes.md"));

    // 1. Quarantine: rescued, moved aside, build output freed, project kept.
    let (_, doc) = stale_yes(&sb, &["--grace", "0s"]);
    let act = action(&doc, "w1").expect("w1 was acted on");
    assert_eq!(text(act, &["result"]), "quarantined", "{act:?}");
    assert_eq!(int(act, &["bytes_freed"]), 250_000);
    assert!(!tree.exists(), "the tree left its path");
    let held = quarantined_tree(&sb);
    assert!(!held.join("target").exists(), "build output freed");
    for (path, body) in &project {
        assert_eq!(
            &fs::read_to_string(held.join(path)).unwrap(),
            body,
            "{path}"
        );
    }
    let record = sb.record(&id);
    assert_eq!(text(&record, &["state"]), "quarantined");
    assert!(!text(&record, &["reclaim", "due_at"]).is_empty());

    // 2. Purge: due (grace 0s), unchanged, so deleted.
    let (_, doc) = stale_yes(&sb, &[]);
    assert_eq!(verdict(&doc, "w1"), "due");
    let act = action(&doc, "w1").expect("w1 was purged");
    assert_eq!(text(act, &["result"]), "purged", "{act:?}");
    assert!(!held.exists(), "the quarantined tree is gone");
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");

    // 3. The work comes back from the rescue.
    let back = sb.restored(&id, &sb.0.join("recovered"));
    let back: Vec<(String, String)> = back
        .into_iter()
        .filter(|(p, _)| p != ".checkpoint-workspace")
        .collect();
    assert_eq!(back, project);
}

#[test]
fn the_grace_period_holds_and_an_ordinary_reclaim_cannot_cut_it_short() {
    if !sudo_ok("grace") {
        return;
    }
    let sb = Sandbox::new("stale-grace");
    let tree = sb.tree("w1");
    sb.adopt(&tree);
    let (_, doc) = stale_yes(&sb, &["--grace", "24h"]);
    assert_eq!(
        text(action(&doc, "w1").unwrap(), &["result"]),
        "quarantined"
    );
    let held = quarantined_tree(&sb);
    let before = snapshot(&held);

    let (_, doc) = stale_yes(&sb, &[]);
    assert_eq!(verdict(&doc, "w1"), "quarantined");
    assert!(action(&doc, "w1").is_none(), "not due: nothing is done");

    let plain = sb.ckpt(&["ws", "reclaim", "w1", "--yes"]);
    assert_eq!(plain.code, 1, "{}{}", plain.stdout, plain.stderr);
    assert!(plain.stderr.contains("ws/quarantined"), "{}", plain.stderr);
    assert_eq!(snapshot(&held), before, "nothing in quarantine was touched");
}

#[test]
fn a_file_changed_in_quarantine_is_held_and_move_back_returns_it_with_the_change() {
    if !sudo_ok("held") {
        return;
    }
    let sb = Sandbox::new("stale-held");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    stale_yes(&sb, &["--grace", "0s"]);
    let held = quarantined_tree(&sb);
    fs::write(held.join("docs/notes.md"), "written after the rescue\n").unwrap();

    let (_, doc) = stale_yes(&sb, &[]);
    let act = action(&doc, "w1").unwrap();
    assert_eq!(text(act, &["result"]), "held", "{act:?}");
    assert_eq!(text(act, &["code"]), "ws/stale-held");
    assert!(
        held.join("docs/notes.md").exists(),
        "a held tree is not deleted"
    );
    assert_eq!(text(&sb.record(&id), &["state"]), "held");

    // Held: a later run leaves it alone, an ordinary reclaim refuses.
    let (_, doc) = stale_yes(&sb, &[]);
    assert_eq!(verdict(&doc, "w1"), "held");
    assert!(action(&doc, "w1").is_none());
    let plain = sb.ckpt(&["ws", "reclaim", "w1", "--yes"]);
    assert!(plain.stderr.contains("ws/stale-held"), "{}", plain.stderr);
    assert!(held.exists());

    let before = snapshot(&held);
    let dry = sb.ckpt(&["ws", "reclaim", "w1", "--move-back", "--dry-run"]);
    assert_eq!(dry.code, 2, "{}{}", dry.stdout, dry.stderr);
    assert!(dry.stderr.contains("cli/usage"), "{}", dry.stderr);
    assert_eq!(snapshot(&held), before);
    assert!(!tree.exists());
    assert_eq!(text(&sb.record(&id), &["state"]), "held");

    let back = sb.ckpt(&["ws", "reclaim", "w1", "--move-back", "--json"]);
    assert_eq!(back.code, 0, "{}{}", back.stdout, back.stderr);
    assert_eq!(text(&json(&back), &["action"]), "moved-back");
    assert_eq!(
        fs::read_to_string(tree.join("docs/notes.md")).unwrap(),
        "written after the rescue\n"
    );
    assert!(!held.exists());
    let record = sb.record(&id);
    assert_eq!(text(&record, &["state"]), "ready");
    assert!(record.as_object().unwrap().get("reclaim").is_none());
}

#[test]
fn a_process_in_a_quarantined_tree_when_its_purge_comes_holds_it() {
    if !sudo_ok("purge-in-use") {
        return;
    }
    let sb = Sandbox::new("stale-purge-held");
    let tree = sb.tree("w1");
    sb.adopt(&tree);
    stale_yes(&sb, &["--grace", "0s"]);
    let held = quarantined_tree(&sb);
    let _agent = working_in(&held.join("src"));
    let (_, doc) = stale_yes(&sb, &[]);
    let act = action(&doc, "w1").unwrap();
    let message = text(act, &["message"]);
    if cfg!(windows) && message.contains("the next stale reclaim looks at it again") {
        // Windows did not say that the program is this user's.
        assert_eq!(text(act, &["result"]), "refused", "{act:?}");
    } else {
        assert_eq!(text(act, &["result"]), "held", "{act:?}");
    }
    let program = if cfg!(windows) { "(pid " } else { "sleep" };
    assert!(message.contains(program), "{act:?}");
    assert!(held.join("src/lib.rs").exists());
}

/// H106: an agent starts in the tree after the candidate scan, before the
/// move. The rescan after the move sees it; the tree goes back and NOTHING
/// is deleted, build output included.
#[test]
fn an_agent_that_starts_in_the_tree_just_before_the_move_sends_it_back_untouched() {
    if !sudo_ok("h106") {
        return;
    }
    let sb = Sandbox::new("stale-h106");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let before = snapshot(&tree);
    let signal = sb.0.join("pause.signal");
    let release = sb.0.join("pause.release");
    let child = Command::new(ws_sandbox::BIN)
        .current_dir(sb.project())
        .args([
            "ws",
            "reclaim",
            "--stale",
            "--yes",
            "--sudo-scan",
            "--idle",
            "0s",
            "--json",
        ])
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env(
            "CHECKPOINT_PAUSE_AT",
            "ws-reclaim:intent-recorded-before-rename",
        )
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !signal.exists() {
        assert!(Instant::now() < deadline, "the pause never engaged");
        std::thread::sleep(Duration::from_millis(5));
    }
    let agent = working_in(&tree.join("src"));
    fs::write(&release, "go").unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let doc = checkpoint_format::parse_json(&stdout).unwrap();
    let act = action(&doc, "w1").expect("w1 was attempted");
    // Windows does not even move it.
    let code = if cfg!(windows) {
        "ws/in-use"
    } else {
        "ws/stale-in-use"
    };
    assert_eq!(text(act, &["code"]), code, "{act:?}");
    drop(agent);
    assert_eq!(
        snapshot(&tree),
        before,
        "moved back with everything, target/ included"
    );
    let trash_holds_something = sb
        .ws_dir()
        .join(".ckpt-trash")
        .read_dir()
        .is_ok_and(|mut d| d.next().is_some());
    assert!(!trash_holds_something, "nothing is left in the trash area");
    assert_eq!(text(&sb.record(&id), &["state"]), "ready");
}

/// A crash after the move, before the quarantine is recorded, leaves a
/// `reclaiming` record whose `due_at` says it was a stale reclaim: an
/// ordinary resume refuses, and the next stale run finishes the quarantine.
#[test]
fn a_crash_before_the_quarantine_is_recorded_never_becomes_an_early_delete() {
    if !sudo_ok("crash") {
        return;
    }
    let sb = Sandbox::new("stale-crash");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let crashed = sb.ckpt_crash(
        "ws-reclaim:renamed-to-trash-unverified",
        &[
            "ws",
            "reclaim",
            "--stale",
            "--yes",
            "--sudo-scan",
            "--idle",
            "0s",
            "--grace",
            "24h",
        ],
    );
    assert_ne!(crashed.code, 0);
    let record = sb.record(&id);
    assert_eq!(text(&record, &["state"]), "reclaiming");
    assert!(!text(&record, &["reclaim", "due_at"]).is_empty());
    let held = quarantined_tree(&sb);
    let before = snapshot(&held);

    let plain = sb.ckpt(&["ws", "reclaim", "w1", "--yes"]);
    assert_eq!(plain.code, 1, "{}{}", plain.stdout, plain.stderr);
    assert!(plain.stderr.contains("ws/quarantined"), "{}", plain.stderr);
    assert_eq!(snapshot(&held), before);

    let (_, doc) = stale_yes(&sb, &[]);
    let _ = doc;
    let record = sb.record(&id);
    assert_eq!(text(&record, &["state"]), "quarantined", "{record:?}");
    assert!(held.join("src/lib.rs").exists());
    assert!(
        !held.join("target").exists(),
        "the finished quarantine freed the build output"
    );
}

/// A linked worktree of `<sb>/repos/r1` at `<ws>/wt1` on branch `feat`
/// (pushed), with an uncommitted edit, adopted.
fn linked_worktree(sb: &Sandbox) -> (PathBuf, PathBuf, String) {
    let main = ws_sandbox::repo(sb, "r1");
    ws_sandbox::with_origin(sb, &main, "r1");
    let wt = sb.ws_dir().join("wt1");
    ws_sandbox::git(
        &main,
        &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
    );
    ws_sandbox::git(&main, &["push", "-q", "origin", "feat"]);
    ws_sandbox::write(&wt, "src/main.rs", "fn main() { /* edited */ }\n");
    let id = sb.adopt(&wt);
    (main, wt, id)
}

fn worktree_list(main: &Path) -> String {
    ws_sandbox::git(main, &["worktree", "list", "--porcelain"])
}

/// H114: the quarantine locks the linked worktree's registration with its
/// own reason, so `git worktree prune` leaves it; the purge removes the
/// registration (the branch stays in the shared repository).
#[test]
fn a_quarantined_linked_worktree_is_locked_against_prune_and_its_purge_unregisters_it() {
    if !sudo_ok("h114-purge") || !ws_sandbox::git_available() {
        return;
    }
    let sb = Sandbox::new("stale-h114");
    let (main, wt, id) = linked_worktree(&sb);
    let (_, doc) = stale_yes(&sb, &["--grace", "0s"]);
    assert_eq!(
        text(action(&doc, "wt1").unwrap(), &["result"]),
        "quarantined",
        "{doc:?}"
    );
    let admin = main.join(".git/worktrees/wt1");
    let lock = fs::read_to_string(admin.join("locked")).expect("locked");
    assert!(
        lock.starts_with(&format!("ckpt-quarantine {id} ")),
        "{lock}"
    );
    ws_sandbox::git(&main, &["worktree", "prune"]);
    assert!(admin.is_dir(), "prune left the locked registration");
    assert!(worktree_list(&main).contains("locked"));
    assert!(!wt.exists());

    let (_, doc) = stale_yes(&sb, &[]);
    assert_eq!(
        text(action(&doc, "wt1").unwrap(), &["result"]),
        "purged",
        "{doc:?}"
    );
    assert!(
        !admin.exists(),
        "the purge removed the registration, lock and all"
    );
    assert!(!worktree_list(&main).contains("wt1"));
    assert!(ws_sandbox::git(&main, &["branch", "--list", "feat"]).contains("feat"));
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
}

/// The working files still match the rescue. Only the index can stop
/// this purge, and the draft must survive both the hold and the move back.
#[test]
fn a_draft_staged_in_quarantine_stops_the_purge() {
    if !sudo_ok("staged-purge") || !ws_sandbox::git_available() {
        return;
    }
    let sb = Sandbox::new("staged-purge");
    let (main, wt, id) = linked_worktree(&sb);
    stale_yes(&sb, &["--grace", "0s"]);
    let trash = quarantined_tree(&sb);
    let file = trash.join("src/main.rs");
    let working = fs::read(&file).unwrap();
    fs::write(&file, "staged draft\n").unwrap();
    ws_sandbox::git(&trash, &["add", "src/main.rs"]);
    let oid = ws_sandbox::git(&trash, &["rev-parse", ":src/main.rs"]);
    fs::write(&file, &working).unwrap();

    let (_, doc) = stale_yes(&sb, &[]);
    let act = action(&doc, "wt1").unwrap();
    assert_eq!(text(act, &["result"]), "held", "{act:?}");
    assert!(
        text(act, &["message"]).contains("ws/reclaim-staged"),
        "{act:?}"
    );
    assert_eq!(text(&sb.record(&id), &["state"]), "held");
    assert!(main.join(".git/worktrees/wt1/locked").is_file());
    assert_eq!(ws_sandbox::git(&trash, &["rev-parse", ":src/main.rs"]), oid);
    let back = sb.ckpt(&["ws", "reclaim", "wt1", "--move-back"]);
    assert_eq!(back.code, 0, "{}{}", back.stdout, back.stderr);
    assert_eq!(ws_sandbox::git(&wt, &["rev-parse", ":src/main.rs"]), oid);
    assert_eq!(fs::read(wt.join("src/main.rs")).unwrap(), working);
}

#[test]
fn moving_a_quarantined_linked_worktree_back_removes_only_its_own_lock() {
    if !sudo_ok("h114-back") || !ws_sandbox::git_available() {
        return;
    }
    let sb = Sandbox::new("stale-h114-back");
    let (main, wt, _id) = linked_worktree(&sb);
    stale_yes(&sb, &["--grace", "24h"]);
    let admin = main.join(".git/worktrees/wt1");
    let ours = fs::read_to_string(admin.join("locked")).unwrap();
    let back = sb.ckpt(&["ws", "reclaim", "wt1", "--move-back"]);
    assert_eq!(back.code, 0, "{}{}", back.stdout, back.stderr);
    assert!(
        !admin.join("locked").exists(),
        "our lock went with the quarantine"
    );
    assert_eq!(
        fs::read_to_string(wt.join("src/main.rs")).unwrap(),
        "fn main() { /* edited */ }\n"
    );
    assert!(ws_sandbox::git(&wt, &["status", "--porcelain"]).contains("src/main.rs"));
    // A move back that was killed before it took its lock off: the workspace is
    // ready, and the next quarantine takes the lock over (H114).
    fs::write(admin.join("locked"), &ours).unwrap();
    let (_, doc) = stale_yes(&sb, &["--grace", "24h"]);
    let done = action(&doc, "wt1").expect("it is taken");
    assert_eq!(text(done, &["result"]), "quarantined", "{doc:?}");
    let now = fs::read_to_string(admin.join("locked")).unwrap();
    assert!(now.starts_with("ckpt-quarantine ") && now != ours, "{now}");
}

#[test]
fn a_worktree_the_user_locked_is_never_quarantined() {
    if !sudo_ok("h114-user-lock") || !ws_sandbox::git_available() {
        return;
    }
    let sb = Sandbox::new("stale-h114-user");
    let (main, wt, id) = linked_worktree(&sb);
    ws_sandbox::git(
        &main,
        &["worktree", "lock", "--reason", "mine", wt.to_str().unwrap()],
    );
    let before = snapshot(&wt);
    let (_, doc) = stale_yes(&sb, &["--grace", "0s"]);
    assert_ne!(verdict(&doc, "wt1"), "candidate");
    assert!(action(&doc, "wt1").is_none());
    assert_eq!(snapshot(&wt), before);
    assert_eq!(
        fs::read_to_string(main.join(".git/worktrees/wt1/locked"))
            .unwrap()
            .trim(),
        "mine"
    );
    assert_eq!(text(&sb.record(&id), &["state"]), "ready");
}

/// What a timer runs: due quarantines are purged, no new tree is taken.
#[test]
fn purge_only_finishes_due_quarantines_and_takes_no_new_tree() {
    if !sudo_ok("purge-only") {
        return;
    }
    let sb = Sandbox::new("stale-purge-only");
    let first = sb.tree("w1");
    sb.adopt(&first);
    stale_yes(&sb, &["--grace", "0s"]);
    let second = sb.tree("w2");
    let id2 = sb.adopt(&second);
    let (_, doc) = stale_yes(&sb, &["--purge-only"]);
    assert_eq!(text(action(&doc, "w1").unwrap(), &["result"]), "purged");
    assert_eq!(verdict(&doc, "w2"), "candidate");
    assert!(action(&doc, "w2").is_none(), "not taken");
    assert!(second.join("target").exists());
    assert_eq!(text(&sb.record(&id2), &["state"]), "ready");
}

/// Review finding 1: two acting runs never interleave on one store. A run
/// paused mid-way holds the run lock; a second run and a move-back refuse
/// `ws/stale-busy` and change nothing.
#[test]
fn a_second_stale_run_or_move_back_while_one_is_running_refuses_busy() {
    if !sudo_ok("busy") {
        return;
    }
    let sb = Sandbox::new("stale-busy");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let signal = sb.0.join("pause.signal");
    let release = sb.0.join("pause.release");
    let first = Command::new(ws_sandbox::BIN)
        .current_dir(sb.project())
        .args([
            "ws",
            "reclaim",
            "--stale",
            "--yes",
            "--sudo-scan",
            "--idle",
            "0s",
            "--json",
        ])
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env(
            "CHECKPOINT_PAUSE_AT",
            "ws-reclaim:intent-recorded-before-rename",
        )
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !signal.exists() {
        assert!(Instant::now() < deadline, "the pause never engaged");
        std::thread::sleep(Duration::from_millis(5));
    }
    let second = sb.ckpt(&[
        "ws",
        "reclaim",
        "--stale",
        "--yes",
        "--sudo-scan",
        "--idle",
        "0s",
    ]);
    let back = sb.ckpt(&["ws", "reclaim", "w1", "--move-back"]);
    fs::write(&release, "go").unwrap();
    let first = first.wait_with_output().unwrap();
    assert_eq!(second.code, 1, "{}{}", second.stdout, second.stderr);
    assert!(second.stderr.contains("ws/stale-busy"), "{}", second.stderr);
    assert!(back.stderr.contains("ws/stale-busy"), "{}", back.stderr);
    assert_eq!(
        first.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(text(&sb.record(&id), &["state"]), "quarantined");
}

/// Review finding 2: a stale reclaim that crashed BEFORE its move leaves
/// the tree in place with `due_at`; an ordinary reclaim must not delete it.
#[test]
fn an_ordinary_reclaim_refuses_a_stale_reclaim_that_crashed_before_its_move() {
    if !sudo_ok("crash-before-move") {
        return;
    }
    let sb = Sandbox::new("stale-crash-in-place");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let crashed = sb.ckpt_crash(
        "ws-reclaim:intent-recorded-tree-in-place",
        &[
            "ws",
            "reclaim",
            "--stale",
            "--yes",
            "--sudo-scan",
            "--idle",
            "0s",
        ],
    );
    assert_ne!(crashed.code, 0);
    let before = snapshot(&tree);
    let plain = sb.ckpt(&["ws", "reclaim", "w1", "--yes"]);
    assert_eq!(plain.code, 1, "{}{}", plain.stdout, plain.stderr);
    assert!(plain.stderr.contains("ws/quarantined"), "{}", plain.stderr);
    assert_eq!(snapshot(&tree), before, "nothing was deleted");
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaiming");

    // Review finding 4: move-back recovers it in place.
    let back = sb.ckpt(&["ws", "reclaim", "w1", "--move-back"]);
    assert_eq!(back.code, 0, "{}{}", back.stdout, back.stderr);
    assert_eq!(snapshot(&tree), before);
    assert_eq!(text(&sb.record(&id), &["state"]), "ready");
}

/// Review finding 3: continuing a stale reclaim that crashed before its move
/// looks at activity again: edits since then keep the tree out.
#[test]
fn continuing_an_interrupted_quarantine_still_respects_idle() {
    if !sudo_ok("interrupted-idle") {
        return;
    }
    let sb = Sandbox::new("stale-interrupted-idle");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let crashed = sb.ckpt_crash(
        "ws-reclaim:intent-recorded-tree-in-place",
        &[
            "ws",
            "reclaim",
            "--stale",
            "--yes",
            "--sudo-scan",
            "--idle",
            "0s",
        ],
    );
    assert_ne!(crashed.code, 0);
    ws_sandbox::write(&tree, "src/new.rs", "fn fresh() {}\n");
    let out = sb.ckpt(&["ws", "reclaim", "--stale", "--yes", "--sudo-scan", "--json"]);
    let doc = json(&out);
    assert!(action(&doc, "w1").is_none(), "{}", out.stdout);
    assert!(tree.join("target").exists(), "build output kept");
    assert!(tree.join("src/new.rs").exists());
    let (_, doc) = stale_yes(&sb, &[]);
    assert_eq!(
        text(action(&doc, "w1").unwrap(), &["result"]),
        "quarantined"
    );
    assert_eq!(text(&sb.record(&id), &["state"]), "quarantined");
}

/// Review finding 5: a tree taken back is no longer released.
#[test]
fn moving_a_tree_back_clears_its_release() {
    if !sudo_ok("move-back-release") {
        return;
    }
    let sb = Sandbox::new("stale-unrelease");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    assert_eq!(sb.ckpt(&["ws", "release", "w1"]).code, 0);
    let (_, doc) = stale_yes(&sb, &["--released-only", "--grace", "24h"]);
    assert_eq!(
        text(action(&doc, "w1").unwrap(), &["result"]),
        "quarantined"
    );
    assert_eq!(sb.ckpt(&["ws", "reclaim", "w1", "--move-back"]).code, 0);
    let record = sb.record(&id);
    assert!(
        record.as_object().unwrap().get("released_at").is_none(),
        "{record:?}"
    );
    let (_, doc) = stale_yes(&sb, &["--released-only"]);
    assert!(action(&doc, "w1").is_none(), "not taken again");
    assert!(tree.join("src/lib.rs").exists());
}

/// Re-review finding 1: a purge that crashed before its delete can still be
/// moved back, and `ws list` says what to do.
#[test]
fn a_purge_that_crashed_before_deleting_can_be_moved_back() {
    if !sudo_ok("purge-crash-back") {
        return;
    }
    let sb = Sandbox::new("stale-purge-crash");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    stale_yes(&sb, &["--grace", "0s"]);
    let crashed = sb.ckpt_crash(
        "ws-reclaim:trash-verified-rescue-unstamped",
        &[
            "ws",
            "reclaim",
            "--stale",
            "--yes",
            "--sudo-scan",
            "--idle",
            "0s",
        ],
    );
    assert_ne!(crashed.code, 0);
    let record = sb.record(&id);
    assert_eq!(text(&record, &["reclaim", "phase"]), "purging");
    let list = sb.ckpt(&["ws", "list"]);
    assert!(
        list.stdout.contains("a purge stopped part way"),
        "{}",
        list.stdout
    );
    let plain = sb.ckpt(&["ws", "reclaim", "w1", "--yes"]);
    assert!(plain.stderr.contains("ws/quarantined"), "{}", plain.stderr);
    let back = sb.ckpt(&["ws", "reclaim", "w1", "--move-back"]);
    assert_eq!(back.code, 0, "{}{}", back.stdout, back.stderr);
    assert!(tree.join("src/lib.rs").exists());
    assert_eq!(text(&sb.record(&id), &["state"]), "ready");
}

/// H116: a purge stopped after its rescue was final and before its delete
/// began is still a purge. The next run looks for activity and compares the
/// content again, so a file changed in the meantime holds the tree; it is
/// never saved as a delta rescue and deleted. Each stop point is crashed in
/// turn; the record says `purging` until the first unlink.
#[test]
fn a_purge_stopped_before_its_delete_began_is_purged_again_and_a_change_holds_it() {
    if !sudo_ok("purge-crash-before-delete") {
        return;
    }
    for seam in [
        "ws-reclaim:trash-verified-rescue-unstamped",
        "ws-reclaim:deleting-recorded-nothing-deleted",
    ] {
        let sb = Sandbox::new("stale-purge-predelete");
        let tree = sb.tree("w1");
        let id = sb.adopt(&tree);
        stale_yes(&sb, &["--grace", "0s"]);
        let crashed = sb.ckpt_crash(
            seam,
            &[
                "ws",
                "reclaim",
                "--stale",
                "--yes",
                "--sudo-scan",
                "--idle",
                "0s",
            ],
        );
        assert!(
            crashed.stdout.contains("CRASH-POINT"),
            "{seam}: {}{}",
            crashed.stdout,
            crashed.stderr
        );
        let record = sb.record(&id);
        assert_eq!(
            text(&record, &["reclaim", "phase"]),
            "purging",
            "{seam}: {record:?}"
        );
        // Work lands in the quarantined tree before the next run.
        let held = quarantined_tree(&sb);
        ws_sandbox::write(&held, "docs/notes.md", "written after the purge stopped\n");
        assert!(!sb.stamped(&id), "{seam}");
        sb.stamp_as_0_1_1(&id);

        let (_, doc) = stale_yes(&sb, &["--purge-only"]);
        assert_eq!(verdict(&doc, "w1"), "due", "{seam}: {doc:?}");
        let act = action(&doc, "w1").expect("w1 was acted on");
        assert_eq!(text(act, &["code"]), "ws/stale-held", "{seam}: {act:?}");
        assert_eq!(text(&sb.record(&id), &["state"]), "held", "{seam}");
        // Nothing deletes a held tree, so `gc` does not close its saves.
        assert!(!sb.gc_closes(&id, 60), "{seam}");
        assert_eq!(
            fs::read_to_string(held.join("docs/notes.md")).unwrap(),
            "written after the purge stopped\n",
            "{seam}"
        );
        let back = sb.ckpt(&["ws", "reclaim", "w1", "--move-back"]);
        assert_eq!(back.code, 0, "{seam}: {}{}", back.stdout, back.stderr);
        assert_eq!(
            fs::read_to_string(tree.join("docs/notes.md")).unwrap(),
            "written after the purge stopped\n",
            "{seam}"
        );
    }
}

/// H116: an older binary's purge recorded `deleting` before its last look,
/// with `delete_started` still false. Such a record is a purge that has not
/// begun to delete: it is purged again, so a change holds the tree, and it
/// can be moved back. (The record is written as that binary left it.)
#[test]
fn an_older_binarys_purge_stopped_before_its_delete_is_purged_again() {
    if !sudo_ok("purge-older-deleting") {
        return;
    }
    let sb = Sandbox::new("stale-purge-older");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    stale_yes(&sb, &["--grace", "0s"]);
    let crashed = sb.ckpt_crash(
        "ws-reclaim:trash-verified-rescue-unstamped",
        &[
            "ws",
            "reclaim",
            "--stale",
            "--yes",
            "--sudo-scan",
            "--idle",
            "0s",
        ],
    );
    assert!(crashed.stdout.contains("CRASH-POINT"), "{}", crashed.stdout);
    let file = sb.store().join("workspaces").join(format!("{id}.json"));
    let body = fs::read_to_string(&file).unwrap();
    assert!(body.contains("\"phase\":\"purging\""), "{body}");
    assert!(body.contains("\"delete_started\":false"), "{body}");
    fs::write(
        &file,
        body.replace("\"phase\":\"purging\"", "\"phase\":\"deleting\""),
    )
    .unwrap();
    assert_eq!(text(&sb.record(&id), &["reclaim", "phase"]), "deleting");

    let held = quarantined_tree(&sb);
    ws_sandbox::write(&held, "docs/notes.md", "written after the purge stopped\n");
    // Not something an ordinary reclaim finishes.
    let plain = sb.ckpt(&["ws", "reclaim", "w1", "--yes"]);
    assert!(plain.stderr.contains("ws/quarantined"), "{}", plain.stderr);
    assert!(plain.stderr.contains("purges it again"), "{}", plain.stderr);
    let (_, doc) = stale_yes(&sb, &["--purge-only"]);
    assert_eq!(verdict(&doc, "w1"), "due", "{doc:?}");
    let act = action(&doc, "w1").expect("w1 was acted on");
    assert_eq!(text(act, &["code"]), "ws/stale-held", "{act:?}");
    assert_eq!(text(&sb.record(&id), &["state"]), "held");
    let back = sb.ckpt(&["ws", "reclaim", "w1", "--move-back"]);
    assert_eq!(back.code, 0, "{}{}", back.stdout, back.stderr);
    assert_eq!(
        fs::read_to_string(tree.join("docs/notes.md")).unwrap(),
        "written after the purge stopped\n"
    );
}

/// Re-review finding 2: a purge whose content check passed and whose delete
/// crashed part way is finished by the timer's `--purge-only` run.
#[test]
fn a_purge_that_crashed_mid_delete_is_finished_by_purge_only() {
    if !sudo_ok("purge-crash-finish") {
        return;
    }
    let sb = Sandbox::new("stale-purge-finish");
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    stale_yes(&sb, &["--grace", "0s"]);
    let crashed = sb.ckpt_crash(
        "ws-reclaim:mid-delete",
        &[
            "ws",
            "reclaim",
            "--stale",
            "--yes",
            "--sudo-scan",
            "--idle",
            "0s",
        ],
    );
    assert_ne!(crashed.code, 0);
    assert_eq!(text(&sb.record(&id), &["reclaim", "phase"]), "deleting");
    let (_, doc) = stale_yes(&sb, &["--purge-only"]);
    assert_eq!(verdict(&doc, "w1"), "finish");
    assert_eq!(
        text(action(&doc, "w1").unwrap(), &["result"]),
        "purged",
        "{doc:?}"
    );
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
    let back = sb.restored(&id, &sb.0.join("recovered"));
    assert!(back.iter().any(|(p, _)| p == "docs/notes.md"), "{back:?}");
}
