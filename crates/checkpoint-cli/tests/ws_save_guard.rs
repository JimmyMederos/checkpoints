//! `ckpt ws save` refuses while a restore is interrupted (docs/HAZARDS.md R7):
//! a workspace may be the very tree the restore was into, and saving it would
//! record a half-switched tree on the workspace's line. Linux only, like every
//! `ws` command (Windows refuses the whole family: W12).
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use ws_sandbox::Sandbox;

#[test]
fn ws_save_refuses_while_a_restore_into_the_workspace_is_interrupted() {
    let sb = Sandbox::new("ws-save-guard");
    let tree = sb.tree("w1");
    sb.adopt(&tree);
    std::fs::write(tree.join("src/lib.rs"), "pub fn edited() {}\n").unwrap();
    std::fs::write(tree.join("docs/notes.md"), "edited notes\n").unwrap();
    // A real interruption: a restore of the project's checkpoint into the
    // workspace tree, killed after its first write.
    let killed = sb.ckpt_crash(
        "restore:mid-write",
        &[
            "restore-files",
            "main",
            "--root",
            tree.to_str().unwrap(),
            "--accept-different-root",
            "--yes",
            "--confirm-unusual",
        ],
    );
    assert_ne!(killed.code, 0, "{}", killed.stderr);
    assert!(sb.store().join("restore/restore-intent.json").exists());

    let before = std::fs::read_dir(sb.store().join("heads")).unwrap().count();
    let out = sb.ckpt(&["ws", "save", "w1"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("ws/interrupted-restore-present"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("--continue"), "{}", out.stderr);
    assert_eq!(
        std::fs::read_dir(sb.store().join("heads")).unwrap().count(),
        before,
        "no head was written"
    );

    // Resolved, it saves.
    let done = sb.ckpt(&["restore-files", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    let saved = sb.ckpt(&["ws", "save", "w1"]);
    assert_eq!(saved.code, 0, "{}{}", saved.stdout, saved.stderr);
}

/// HAZARDS H135: an interrupted restore into one workspace no longer
/// freezes `ws save` of another; the interrupted one still refuses.
#[test]
fn ws_save_of_another_workspace_runs_beside_an_interrupted_restore() {
    let sb = Sandbox::new("ws-save-beside");
    let w1 = sb.tree("w1");
    let w2 = sb.tree("w2");
    sb.adopt(&w1);
    sb.adopt(&w2);
    std::fs::write(w1.join("src/lib.rs"), "pub fn edited() {}\n").unwrap();
    std::fs::write(w2.join("src/lib.rs"), "pub fn other() {}\n").unwrap();
    let killed = sb.ckpt_crash(
        "restore:mid-write",
        &[
            "restore-files",
            "main",
            "--root",
            w1.to_str().unwrap(),
            "--accept-different-root",
            "--yes",
            "--confirm-unusual",
        ],
    );
    assert_ne!(killed.code, 0, "{}", killed.stderr);
    assert!(sb.store().join("restore/restore-intent.json").exists());

    let beside = sb.ckpt(&["ws", "save", "w2"]);
    assert_eq!(beside.code, 0, "{}{}", beside.stdout, beside.stderr);
    let over = sb.ckpt(&["ws", "save", "w1"]);
    assert_eq!(over.code, 1, "{}{}", over.stdout, over.stderr);
    assert!(
        over.stderr.contains("ws/interrupted-restore-present"),
        "{}",
        over.stderr
    );
}

/// HAZARDS R19 (PR #26 review 1, item 2): `ws reclaim --yes` reads the restore
/// record through the shared restore guard it holds, when it plans and in its
/// last look before the rename, and a record it cannot inspect refuses the
/// reclaim (it used to read as "no restore", and the tree was moved). Paused
/// before the rename, the record's name in the held `restore/` is made a
/// directory: the reclaim stops, with the tree where it was.
#[test]
fn ws_reclaim_refuses_when_the_restore_record_cannot_be_inspected() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let sb = Sandbox::new("reclaim-record-uninspectable");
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
            "ws-reclaim:intent-recorded-before-rename",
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
    std::fs::create_dir_all(sb.store().join("restore/restore-intent.json")).unwrap();
    std::fs::write(&release, b"go\n").unwrap();
    let output = child.wait_with_output().unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_ne!(output.status.code(), Some(0), "{said}");
    assert!(said.contains("ws/cannot-tell"), "{said}");
    assert!(said.contains("cannot be inspected"), "{said}");
    assert!(tree.join("src/lib.rs").exists(), "the tree was not moved");
    let trash = sb.ws_dir().join(".ckpt-trash");
    let moved = std::fs::read_dir(&trash).map_or(0, |entries| entries.count());
    assert_eq!(moved, 0, "nothing was moved into the trash area");
}
