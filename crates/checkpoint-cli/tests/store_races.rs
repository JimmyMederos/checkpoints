//! Real-process proofs of the races between a save and a collection.
//!
//! Capture (and with it every "the store already holds this object" decision)
//! runs before the store lock. An old, unreferenced object that a save merely
//! DEDUPED can be swept by `ckpt gc --yes` before that save takes the lock
//! and publishes its record. The save must notice under the lock and put the
//! object back from the tree, or refuse; it must never publish a record
//! naming an object that is not there.
//!
//! The interleaving is forced, not timed: the save child is stopped at the
//! pause point `save:captured-before-lock` (capture finished, lock not yet
//! taken), the collection runs to completion, and the child is released.
#![cfg(unix)]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use ws_sandbox::{write, Out, Sandbox, BIN};

const POINT: &str = "save:captured-before-lock";
/// Past the one-hour collection grace window.
const AGE: Duration = Duration::from_secs(2 * 3600);

fn small() -> &'static str {
    "an old small object, referenced by no record\n"
}

/// Bigger than a pack takes, so it is a loose file.
fn big() -> String {
    "b".repeat(1_100_000)
}

/// Make `small()` and `big()` exist in the store as old, unreferenced
/// objects: the small one in a pack written two hours ago, the big one as a
/// loose file with an old mtime.
fn plant_old_orphans(sb: &Sandbox) -> (PathBuf, PathBuf) {
    let store = sb.store();
    let old_ms = (SystemTime::now() - AGE)
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let (bytes, name) = checkpoint_cas::pack::encode_pack(&[(small().as_bytes(), old_ms)]);
    let pack_dir = store.join("objects/pack");
    fs::create_dir_all(&pack_dir).unwrap();
    let pack = pack_dir.join(format!("{name}.pack"));
    fs::write(&pack, bytes).unwrap();

    let publisher = checkpoint_store::Publisher::open(&store).unwrap();
    let receipt = publisher.publish_bytes("seed", big().as_bytes()).unwrap();
    let hash = receipt.hash.as_str().to_string();
    let loose = store.join("objects").join(&hash[..2]).join(&hash);
    let file = fs::OpenOptions::new().write(true).open(&loose).unwrap();
    file.set_modified(SystemTime::now() - AGE).unwrap();
    (pack, loose)
}

struct Paused {
    child: Child,
    release: PathBuf,
}

impl Paused {
    /// Start `ckpt <args>` armed to stop at [`POINT`] and wait until it is
    /// there.
    fn start(sb: &Sandbox, args: &[&str]) -> Paused {
        let tag = args.join("-").replace('/', "_");
        let signal = sb.0.join(format!("signal-{tag}"));
        let release = sb.0.join(format!("release-{tag}"));
        let _ = fs::remove_file(&signal);
        let _ = fs::remove_file(&release);
        let child = Command::new(BIN)
            .current_dir(sb.project())
            .args(args)
            .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
            .env("CHECKPOINT_PAUSE_AT", POINT)
            .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
            .env("CHECKPOINT_PAUSE_RELEASE", &release)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn ckpt");
        let deadline = Instant::now() + Duration::from_secs(60);
        while !signal.exists() {
            assert!(Instant::now() < deadline, "the save never reached {POINT}");
            std::thread::sleep(Duration::from_millis(10));
        }
        Paused { child, release }
    }

    fn release(self) -> Out {
        fs::write(&self.release, "go").unwrap();
        let output = self.child.wait_with_output().expect("wait for ckpt");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }
}

fn assert_verify_clean(sb: &Sandbox) {
    // `verify` alone is not enough: it excuses an object the sweep's receipts
    // say was collected ("retired"), even when a record written after the
    // sweep names it. No object may be excused here, and restoring the line
    // into a scratch directory must re-hash every file back.
    let out = sb.ckpt(&["verify"]);
    assert!(
        out.code == 0 && out.stdout.contains("INTACT") && !out.stdout.contains("[retired]"),
        "the store must verify INTACT with nothing retired, got exit {}:\n{}{}",
        out.code,
        out.stdout,
        out.stderr
    );
}

fn assert_intact(sb: &Sandbox) {
    assert_verify_clean(sb);
    let out = sb.ckpt(&["prove", "--no-tree"]);
    assert!(
        out.code == 0 && out.stdout.contains("PROVED"),
        "the head must restore and re-hash, got exit {}:\n{}{}",
        out.code,
        out.stdout,
        out.stderr
    );
}

fn bare_project(tag: &str) -> Sandbox {
    let sb = Sandbox::bare(tag);
    write(&sb.project(), "small.txt", small());
    write(&sb.project(), "big.bin", &big());
    sb
}

fn collect(sb: &Sandbox) {
    let out = sb.ckpt(&["gc", "--yes"]);
    assert_eq!(out.code, 0, "gc: {}{}", out.stdout, out.stderr);
}

fn assert_swept(pack: &Path, loose: &Path) {
    assert!(
        !loose.exists(),
        "the collection must have swept the loose orphan"
    );
    assert!(
        !pack.exists(),
        "the collection must have swept the packed orphan"
    );
}

#[test]
fn save_republishes_an_object_collected_after_it_was_deduped() {
    let sb = bare_project("race-save");
    let (pack, loose) = plant_old_orphans(&sb);
    let save = Paused::start(&sb, &["save", "--files", "--root", "."]);
    collect(&sb);
    assert_swept(&pack, &loose);
    let out = save.release();
    assert_eq!(out.code, 0, "save: {}{}", out.stdout, out.stderr);
    assert_intact(&sb);
}

#[test]
fn save_refuses_when_the_tree_no_longer_holds_what_was_collected() {
    let sb = bare_project("race-save-changed");
    let (pack, loose) = plant_old_orphans(&sb);
    let save = Paused::start(&sb, &["save", "--files", "--root", "."]);
    collect(&sb);
    assert_swept(&pack, &loose);
    // The file the collected object belonged to is edited meanwhile.
    write(&sb.project(), "small.txt", "edited after the capture\n");
    let out = save.release();
    assert_eq!(out.code, 1, "save: {}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("save/tree-changed"), "{}", out.stderr);
    assert!(sb.head("main").is_none(), "no head may have moved");
    assert_verify_clean(&sb);
    // Running it again captures the new bytes and succeeds.
    let again = sb.ckpt(&["save", "--files", "--root", "."]);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_intact(&sb);
}

#[test]
fn ws_save_republishes_an_object_collected_after_it_was_deduped() {
    let sb = Sandbox::new("race-ws-save");
    let tree = sb.tree("alpha");
    write(&tree, "docs/small.txt", small());
    write(&tree, "docs/big.bin", &big());
    sb.adopt(&tree);
    let (pack, loose) = plant_old_orphans(&sb);
    let save = Paused::start(&sb, &["ws", "save", "alpha"]);
    collect(&sb);
    assert_swept(&pack, &loose);
    let out = save.release();
    assert_eq!(out.code, 0, "ws save: {}{}", out.stdout, out.stderr);
    assert_intact(&sb);
}

#[test]
fn restore_rescue_republishes_an_object_collected_after_it_was_deduped() {
    let sb = Sandbox::new("race-rescue");
    let project = sb.project();
    // The tree now holds work no checkpoint captured; restoring the saved
    // line rescues it first.
    write(&project, "small.txt", small());
    write(&project, "big.bin", &big());
    let (pack, loose) = plant_old_orphans(&sb);
    let restore = Paused::start(
        &sb,
        &["restore-files", "main", "--yes", "--confirm-unusual"],
    );
    let out = sb.ckpt(&["gc", "--yes"]);
    assert_eq!(out.code, 1, "gc: {}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("restore/another-restore-running"),
        "{}",
        out.stderr
    );
    assert!(pack.exists() && loose.exists());
    // An older ckpt does not take the restore guard, and collects all the same.
    checkpoint_store::garbage_collect(checkpoint_store::GcRequest {
        root: sb.store(),
        consented: true,
        project_id: None,
    })
    .unwrap();
    assert_swept(&pack, &loose);
    let out = restore.release();
    assert_eq!(out.code, 0, "restore: {}{}", out.stdout, out.stderr);
    assert_intact(&sb);
}

#[test]
fn ws_reclaim_rescue_republishes_an_object_collected_after_it_was_deduped() {
    let sb = Sandbox::new("race-reclaim");
    let tree = sb.tree("alpha");
    sb.adopt(&tree);
    assert_eq!(sb.ckpt(&["ws", "save", "alpha"]).code, 0);
    write(&tree, "docs/small.txt", small());
    write(&tree, "docs/big.bin", &big());
    let (pack, loose) = plant_old_orphans(&sb);
    let reclaim = Paused::start(&sb, &["ws", "reclaim", "alpha", "--yes"]);
    collect(&sb);
    assert_swept(&pack, &loose);
    let out = reclaim.release();
    assert_eq!(out.code, 0, "reclaim: {}{}", out.stdout, out.stderr);
    assert_intact(&sb);
}

/// `verify` must not let a sweep receipt excuse an object a live record still
/// reaches. The receipts here are real: a collection swept the object while
/// it was an old orphan; a later save then stored it again and a record names
/// it; the file is then lost. The receipt explains WHY it is gone, but the
/// record still needs it, so the store is damaged, not intact.
#[test]
fn verify_is_damaged_when_a_live_record_reaches_an_object_the_receipts_say_was_swept() {
    let sb = bare_project("verify-live");
    let (pack, loose) = plant_old_orphans(&sb);
    collect(&sb);
    assert_swept(&pack, &loose);
    let out = sb.ckpt(&["save", "--files", "--root", "."]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_verify_clean(&sb);
    assert!(loose.exists(), "the save stored the large object again");
    fs::remove_file(&loose).unwrap();

    let out = sb.ckpt(&["verify"]);
    assert_eq!(
        out.code, 1,
        "DAMAGED is exit 1:\n{}{}",
        out.stdout, out.stderr
    );
    assert!(out.stdout.contains("DAMAGED"), "{}", out.stdout);
    assert!(!out.stdout.contains("INTACT"), "{}", out.stdout);
    assert!(
        out.stdout.contains("still reaches it"),
        "the detail must say a live record needs it:\n{}",
        out.stdout
    );
    // And the claim is the receipts' own: it is still explained, not hidden.
    assert!(out.stdout.contains("COLLECTED"), "{}", out.stdout);
    // prove (a real restore) agrees.
    let prove = sb.ckpt(&["prove", "--no-tree"]);
    assert_ne!(prove.code, 0, "{}{}", prove.stdout, prove.stderr);
}

/// HAZARDS H135 (second review): `ckpt save` judges the current head before
/// the store lock and then saves onto it by name. A head deleted in between
/// was silently created again; it is refused instead.
#[test]
fn a_head_deleted_while_a_save_waits_for_the_lock_is_not_created_again() {
    let sb = Sandbox::new("save-head-vanished");
    write(&sb.project(), "README.md", "edited before the save\n");
    let head_file = sb.store().join("heads/main.json");
    assert!(head_file.exists());
    let root = sb.project();
    let paused = Paused::start(&sb, &["save", "--root", root.to_str().unwrap()]);
    fs::remove_file(&head_file).unwrap();
    let out = paused.release();
    assert_ne!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("save/head-vanished"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert!(!head_file.exists(), "the deleted head was created again");
}
