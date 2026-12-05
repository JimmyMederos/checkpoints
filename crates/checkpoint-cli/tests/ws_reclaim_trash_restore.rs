//! A restore into a tree that is already in the trash area (docs/HAZARDS.md
//! R20, PR #26 review 3, item 1). A quarantined tree, or the tree of an
//! ordinary reclaim that stopped after its move, stands at
//! `<parent>/.ckpt-trash/<op>`, and `restore-files --root` can be pointed
//! there. A restore that is killed after recording its intent and before it
//! changes a file leaves the tree matching its rescue, so the purge (or the
//! resumed reclaim) used to delete it and strand the record. Every delete now
//! reads the record through the held restore guard, at the path the tree
//! stands at, and refuses. Linux only, like every `ws` command.
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_format::JsonValue;
use ws_sandbox::{get, json, snapshot, text, Out, Sandbox};

fn sudo_ok(test: &str) -> bool {
    let ok = Command::new("sudo")
        .args(["-n", "true"])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("SKIPPED (needs passwordless sudo for --sudo-scan): {test}");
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
    let doc = json(&out);
    (out, doc)
}

fn action<'a>(doc: &'a JsonValue, name: &str) -> &'a JsonValue {
    get(doc, &["actions"])
        .as_array()
        .unwrap()
        .iter()
        .find(|a| text(a, &["workspace"]) == name)
        .unwrap_or_else(|| panic!("{name} was not acted on: {doc:?}"))
}

/// The single tree in the sandbox's trash area.
fn trashed_tree(sb: &Sandbox) -> PathBuf {
    let trash = sb.ws_dir().join(".ckpt-trash");
    let mut entries: Vec<PathBuf> = fs::read_dir(&trash)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1, "{entries:?}");
    entries.pop().unwrap()
}

fn record_file(sb: &Sandbox) -> PathBuf {
    sb.store().join("restore/restore-intent.json")
}

/// A restore of `main` into `root`, killed after its intent is recorded and
/// before anything in `root` is deleted or written: `root` still matches
/// whatever it matched, and the record names it.
fn interrupt_a_restore_before_any_change(sb: &Sandbox, root: &Path) {
    let out = sb.ckpt_crash(
        "restore:rescued-nothing-deleted",
        &[
            "restore-files",
            "main",
            "--root",
            root.to_str().unwrap(),
            "--accept-different-root",
            "--yes",
            "--confirm-unusual",
        ],
    );
    assert_ne!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(record_file(sb).exists(), "{}{}", out.stdout, out.stderr);
}

/// A quarantined workspace `w1` whose grace has passed, and its tree.
fn quarantined(sb: &Sandbox) -> (String, PathBuf) {
    let tree = sb.tree("w1");
    let id = sb.adopt(&tree);
    let (out, doc) = stale_yes(sb, &["--grace", "0s"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(action(&doc, "w1"), &["result"]), "quarantined");
    (id, trashed_tree(sb))
}

#[test]
fn a_purge_refuses_an_interrupted_restore_into_the_quarantined_tree() {
    if !sudo_ok("purge-restore-record") {
        return;
    }
    let sb = Sandbox::new("purge-restore-in-trash");
    let (id, held) = quarantined(&sb);
    interrupt_a_restore_before_any_change(&sb, &held);
    let before = snapshot(&held);

    let (out, doc) = stale_yes(&sb, &["--purge-only"]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    let act = action(&doc, "w1");
    assert_eq!(text(act, &["action"]), "purge", "{act:?}");
    assert_eq!(
        text(act, &["code"]),
        "ws/restore-interrupted-here",
        "{act:?}"
    );
    assert!(
        text(act, &["message"]).contains(held.to_str().unwrap()),
        "{act:?}"
    );
    assert_eq!(
        snapshot(&held),
        before,
        "the quarantined tree was not touched"
    );
    assert!(record_file(&sb).exists(), "the record is still in place");
    assert_eq!(text(&sb.record(&id), &["state"]), "quarantined");

    // Without --purge-only, the same.
    let (out, doc) = stale_yes(&sb, &[]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        text(action(&doc, "w1"), &["code"]),
        "ws/restore-interrupted-here"
    );
    assert_eq!(snapshot(&held), before);

    let moved = sb.ckpt(&["ws", "reclaim", "w1", "--move-back", "--json"]);
    assert_eq!(moved.code, 1, "{}{}", moved.stdout, moved.stderr);
    assert!(moved.stderr.contains("ws/restore-interrupted-here"));
    assert_eq!(snapshot(&held), before);

    // Resolved, the purge goes ahead: the abort puts back what the tree held.
    let abort = sb.ckpt(&[
        "restore-files",
        "--abort",
        "--accept-different-root",
        "--yes",
        "--confirm-unusual",
    ]);
    assert_eq!(abort.code, 0, "{}{}", abort.stdout, abort.stderr);
    let (out, doc) = stale_yes(&sb, &["--purge-only"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(action(&doc, "w1"), &["result"]), "purged");
    assert!(!held.exists());
}

#[test]
fn a_purge_refuses_a_torn_restore_record_as_cannot_tell() {
    if !sudo_ok("purge-torn-record") {
        return;
    }
    let sb = Sandbox::new("purge-torn-record");
    let (id, held) = quarantined(&sb);
    let record = record_file(&sb);
    fs::create_dir_all(record.parent().unwrap()).unwrap();
    fs::write(&record, b"{\"record_type\": \"restore-in").unwrap();
    let before = snapshot(&held);

    let (out, doc) = stale_yes(&sb, &["--purge-only"]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    let act = action(&doc, "w1");
    assert_eq!(text(act, &["result"]), "cannot_tell", "{act:?}");
    assert_eq!(text(act, &["code"]), "ws/cannot-tell", "{act:?}");
    assert!(
        text(act, &["message"]).contains("cannot be read as a restore record"),
        "{act:?}"
    );
    assert_eq!(
        snapshot(&held),
        before,
        "the quarantined tree was not touched"
    );
    assert_eq!(text(&sb.record(&id), &["state"]), "quarantined");
}

/// An ordinary reclaim stopped right after moving its tree into the trash
/// (`ws-reclaim:renamed-to-trash-unverified`); a restore into the tree there is
/// interrupted; the resumed reclaim refuses before its delete and leaves the
/// tree, and does the same for a torn record.
#[test]
fn a_resumed_reclaim_refuses_an_interrupted_restore_into_the_trashed_tree() {
    let sb = Sandbox::new("resume-restore-in-trash");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let crashed = sb.ckpt_crash(
        "ws-reclaim:renamed-to-trash-unverified",
        &["ws", "reclaim", "alpha", "--yes"],
    );
    assert_ne!(crashed.code, 0, "{}{}", crashed.stdout, crashed.stderr);
    assert!(!tree.exists(), "the tree was moved");
    let trashed = trashed_tree(&sb);
    interrupt_a_restore_before_any_change(&sb, &trashed);
    let before = snapshot(&trashed);

    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert!(said.contains("ws/restore-interrupted-here"), "{said}");
    assert_eq!(
        snapshot(&trashed),
        before,
        "the trashed tree was not touched"
    );
    assert!(record_file(&sb).exists());
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaiming");

    // A torn record in its place: cannot tell, exit 3, the tree stays.
    let aside = sb.store().join("restore/restore-intent.json.kept");
    fs::rename(record_file(&sb), &aside).unwrap();
    fs::write(record_file(&sb), b"{\"record_type\": \"restore-in").unwrap();
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert!(said.contains("ws/cannot-tell"), "{said}");
    assert!(
        said.contains("cannot be read as a restore record"),
        "{said}"
    );
    assert_eq!(
        snapshot(&trashed),
        before,
        "the trashed tree was not touched"
    );
}

/// The last look before the delete, for a reclaim that runs through: paused
/// once the record says `deleting` (`ws-reclaim:deleting-recorded-before-delete`),
/// a torn record is put in place; the reclaim refuses and deletes nothing.
#[test]
fn the_delete_reads_the_restore_record_again_after_its_pause() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let sb = Sandbox::new("delete-reads-record");
    let tree = sb.tree("alpha");
    sb.adopt(&tree);
    let signal = sb.0.join("pause.signal");
    let release = sb.0.join("pause.release");
    let child = Command::new(ws_sandbox::BIN)
        .current_dir(sb.project())
        .args(["ws", "reclaim", "alpha", "--yes", "--json"])
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env(
            "CHECKPOINT_PAUSE_AT",
            "ws-reclaim:deleting-recorded-before-delete",
        )
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ckpt");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !signal.exists() {
        assert!(Instant::now() < deadline, "the pause seam never engaged");
        std::thread::sleep(Duration::from_millis(5));
    }
    let trashed = trashed_tree(&sb);
    let before = snapshot(&trashed);
    let record = record_file(&sb);
    fs::create_dir_all(record.parent().unwrap()).unwrap();
    fs::write(&record, b"{\"record_type\": \"restore-in").unwrap();
    fs::write(&release, b"go\n").unwrap();
    let output = child.wait_with_output().unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(3), "{said}");
    assert!(said.contains("ws/cannot-tell"), "{said}");
    assert_eq!(snapshot(&trashed), before, "nothing was deleted");
}

#[test]
fn a_resumed_quarantine_preserves_ignored_output_with_an_interrupted_restore() {
    if !sudo_ok("resume-quarantine-restore") {
        return;
    }
    let sb = Sandbox::new("resume-quarantine-restore");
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
        ],
    );
    assert!(
        crashed.stdout.contains("CRASH-POINT"),
        "{}{}",
        crashed.stdout,
        crashed.stderr
    );
    let held = trashed_tree(&sb);
    let root = held.join("target");
    assert!(root.join("debug/big.bin").is_file());
    interrupt_a_restore_before_any_change(&sb, &root);
    let before = snapshot(&held);

    let (out, doc) = stale_yes(&sb, &[]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        text(action(&doc, "w1"), &["code"]),
        "ws/restore-interrupted-here"
    );
    assert_eq!(snapshot(&held), before);
    assert_eq!(text(&sb.record(&id), &["reclaim", "phase"]), "intent");
}

#[test]
fn finishing_reclaim_preserves_trash_for_a_matching_or_unreadable_record() {
    for readable in [true, false] {
        let sb = Sandbox::new("restore-root-is-trash");
        let tree = sb.tree("alpha");
        let id = sb.adopt(&tree);
        let crashed = sb.ckpt_crash(
            "ws-reclaim:tree-gone-record-unfinished",
            &["ws", "reclaim", "alpha", "--yes"],
        );
        assert!(
            crashed.stdout.contains("CRASH-POINT"),
            "{}{}",
            crashed.stdout,
            crashed.stderr
        );
        let trash = sb.ws_dir().join(".ckpt-trash");
        assert_eq!(fs::read_dir(&trash).unwrap().count(), 0);
        interrupt_a_restore_before_any_change(&sb, &trash);
        if !readable {
            fs::write(record_file(&sb), b"{").unwrap();
        }
        let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert!(trash.is_dir());
        assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
    }
}

#[test]
fn reclaim_refuses_a_restore_root_relocated_into_the_tree_behind_a_symlink() {
    let sb = Sandbox::new("restore-root-through-symlink");
    let tree = sb.tree("alpha");
    sb.adopt(&tree);
    let outside = sb.0.join("outside");
    let root = outside.join("root");
    fs::create_dir_all(&root).unwrap();
    interrupt_a_restore_before_any_change(&sb, &root);
    fs::rename(&outside, tree.join("incoming")).unwrap();
    std::os::unix::fs::symlink(tree.join("incoming"), &outside).unwrap();
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("ws/restore-interrupted-here"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert!(root.is_dir());

    // With the link removed, the record no longer tells where its root is.
    fs::remove_file(&outside).unwrap();
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("ws/cannot-tell"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert!(tree.join("incoming/root").is_dir());
}

#[test]
fn reclaim_preserves_the_recorded_path_through_an_outward_symlink() {
    let sb = Sandbox::new("restore-root-outward-symlink");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let root = tree.join("data");
    ws_sandbox::write(&root, "original", "restore input\n");
    interrupt_a_restore_before_any_change(&sb, &root);

    let outside = sb.0.join("recovery");
    fs::rename(&root, &outside).unwrap();
    std::os::unix::fs::symlink(&outside, &root).unwrap();

    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("ws/restore-interrupted-here"),
        "{}",
        out.stderr
    );
    assert_eq!(fs::read_link(&root).unwrap(), outside);
    assert_eq!(
        fs::read_to_string(outside.join("original")).unwrap(),
        "restore input\n"
    );
    assert_eq!(text(&sb.record(&id), &["state"]), "ready");
}

#[test]
fn a_history_blocker_cannot_move_back_a_tree_with_an_interrupted_restore() {
    use ws_sandbox::{git, repo, with_origin, write};
    let sb = Sandbox::new("restore-prevents-auto-move-back");
    let tree = repo(&sb, "alpha");
    with_origin(&sb, &tree, "alpha");
    let id = sb.adopt(&tree);
    let crashed = sb.ckpt_crash(
        "ws-reclaim:renamed-to-trash-unverified",
        &["ws", "reclaim", "alpha", "--yes"],
    );
    assert!(
        crashed.stdout.contains("CRASH-POINT"),
        "{}{}",
        crashed.stdout,
        crashed.stderr
    );
    let trash = tree.parent().unwrap().join(".ckpt-trash");
    let held = fs::read_dir(trash).unwrap().next().unwrap().unwrap().path();
    write(&held, "src/main.rs", "fn main() { /* local commit */ }\n");
    git(&held, &["commit", "-qam", "new local commit"]);
    interrupt_a_restore_before_any_change(&sb, &held);
    let before = snapshot(&held);
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("ws/restore-interrupted-here"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert_eq!(snapshot(&held), before);
    assert!(!tree.exists());
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaiming");
}
