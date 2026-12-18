//! A restore into an empty directory has nothing to rescue, and says so
//! instead of leaving a `pre-restore-*` head holding nothing. The rescue
//! exists for what a restore deletes or overwrites; where the directory holds
//! none of it, the rescue is skipped, and only then.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

struct World {
    base: PathBuf,
}

impl World {
    fn new(tag: &str) -> World {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "ckpt-empty-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("home/proj/src")).unwrap();
        let world = World {
            base: fs::canonicalize(&base).unwrap(),
        };
        fs::write(world.proj().join("README.md"), "the project\n").unwrap();
        fs::write(world.proj().join("src/lib.rs"), "pub fn a() {}\n").unwrap();
        assert_eq!(world.run(&["init", "--project", "demo"]).code, 0);
        let out = world.run(&["save"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        world
    }

    fn proj(&self) -> PathBuf {
        self.base.join("home/proj")
    }

    fn empty_dir(&self, name: &str) -> PathBuf {
        let dir = self.base.join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run(&self, args: &[&str]) -> Out {
        let output = Command::new(BIN)
            .current_dir(self.proj())
            .args(args)
            .env("HOME", self.base.join("home"))
            .env_remove("CHECKPOINT_ENV_KEY")
            .env_remove("CHECKPOINT_RS_NOW_MS")
            .output()
            .expect("spawn ckpt");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    fn heads_all(&self) -> String {
        self.run(&["heads", "--all", "--json"]).stdout
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(&self.base)
            .output();
        let _ = checkpoint_testdir::remove_tree(&self.base);
    }
}

fn s(path: &Path) -> &str {
    path.to_str().unwrap()
}

const NOTHING: &str =
    "nothing the restore would replace was present, so there was nothing to rescue";

#[test]
fn h67_restore_files_into_an_empty_directory_makes_no_rescue_head() {
    let w = World::new("restore");
    let target = w.empty_dir("fresh");
    let before = w.heads_all();
    let out = w.run(&[
        "restore-files",
        "main",
        "--root",
        s(&target),
        "--accept-different-root",
        "--yes",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains(NOTHING), "{}", out.stdout);
    assert!(
        !out.stdout.contains("rescued the pre-restore tree"),
        "{}",
        out.stdout
    );
    assert_eq!(
        fs::read_to_string(target.join("README.md")).unwrap(),
        "the project\n"
    );
    assert_eq!(w.heads_all(), before, "a head was made to hold nothing");

    // The machine document says the same: no rescue, said as null.
    let target = w.empty_dir("fresh-json");
    let out = w.run(&[
        "restore-files",
        "main",
        "--root",
        s(&target),
        "--accept-different-root",
        "--yes",
        "--json",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("\"rescue_ref\": null"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.contains("\"rescue_head\": null"),
        "{}",
        out.stdout
    );
    assert_eq!(w.heads_all(), before);
}

#[test]
fn h67_a_directory_with_anything_the_restore_replaces_still_gets_its_rescue() {
    let w = World::new("occupied");
    // An existing file that the restore overwrites.
    let target = w.empty_dir("occupied");
    fs::write(target.join("README.md"), "somebody's own words\n").unwrap();
    let out = w.run(&[
        "restore-files",
        "main",
        "--root",
        s(&target),
        "--accept-different-root",
        "--yes",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout
            .contains("rescued the pre-restore tree as checkpoint"),
        "{}",
        out.stdout
    );
    assert!(!out.stdout.contains(NOTHING), "{}", out.stdout);
    assert!(w.heads_all().contains("pre-restore-"), "{}", w.heads_all());
    // The rescue holds what was overwritten.
    let back = w.empty_dir("brought-back");
    let head = {
        let doc = checkpoint_format::parse_json(&w.heads_all()).unwrap();
        let heads = doc
            .as_object()
            .unwrap()
            .get("heads")
            .and_then(|h| h.as_array())
            .unwrap();
        heads
            .iter()
            .filter_map(|h| h.as_object().unwrap().get("name").and_then(|n| n.as_str()))
            .find(|n| n.starts_with("pre-restore-"))
            .unwrap()
            .to_string()
    };
    let out = w.run(&[
        "restore-files",
        &head,
        "--root",
        s(&back),
        "--accept-different-root",
        "--yes",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        fs::read_to_string(back.join("README.md")).unwrap(),
        "somebody's own words\n"
    );
}

#[test]
fn h67_a_file_the_rescue_cannot_read_is_never_taken_for_an_empty_directory() {
    let w = World::new("unreadable");
    let target = w.empty_dir("locked");
    let locked = target.join("README.md");
    fs::write(&locked, "cannot be read\n").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let before = w.heads_all();
    let out = w.run(&[
        "restore-files",
        "main",
        "--root",
        s(&target),
        "--accept-different-root",
        "--yes",
    ]);
    // Either the restore refuses, or it leaves a rescue; it never reports an
    // empty directory it could not see into.
    assert!(
        !out.stdout.contains(NOTHING),
        "{}{}",
        out.stdout,
        out.stderr
    );
    if out.code == 0 {
        assert_ne!(
            w.heads_all(),
            before,
            "a restore over an unreadable file left no rescue"
        );
    }
    let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o644));
}

#[test]
fn h67_load_and_take_into_an_empty_directory_make_no_rescue_head_either() {
    let w = World::new("load-take");
    let before = w.heads_all();
    let target = w.empty_dir("load-here");
    let out = w.run(&[
        "load",
        "main",
        "--root",
        s(&target),
        "--accept-different-root",
        "--yes",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains(NOTHING), "{}", out.stdout);
    assert!(
        !out.stdout.contains("rescued the pre-load tree"),
        "{}",
        out.stdout
    );
    assert_eq!(w.heads_all(), before);

    let target = w.empty_dir("take-here");
    let out = w.run(&[
        "take",
        "main",
        "--root",
        s(&target),
        "--accept-different-root",
        "--yes",
        "--",
        "README.md",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains(NOTHING), "{}", out.stdout);
    assert!(target.join("README.md").exists());
    assert_eq!(w.heads_all(), before);
}

/// A restore into `target`, which holds only something the capture cannot
/// claim, must leave a rescue head or refuse; it must never say the directory
/// was empty.
fn assert_never_taken_for_empty(w: &World, target: &Path, what: &str) {
    let before = w.heads_all();
    let out = w.run(&[
        "restore-files",
        "main",
        "--root",
        s(target),
        "--accept-different-root",
        "--yes",
    ]);
    assert!(
        !out.stdout.contains(NOTHING),
        "{what}: {}{}",
        out.stdout,
        out.stderr
    );
    if out.code == 0 {
        assert_ne!(
            w.heads_all(),
            before,
            "{what}: the restore ran and left no rescue"
        );
        assert!(
            out.stdout.contains("rescued the pre-restore tree"),
            "{what}: {}",
            out.stdout
        );
    }
}

#[test]
fn h67_a_directory_holding_only_a_fifo_is_never_taken_for_empty() {
    let w = World::new("fifo");
    let target = w.empty_dir("fifo-only");
    let status = Command::new("mkfifo")
        .arg(target.join("pipe"))
        .status()
        .unwrap();
    assert!(status.success());
    assert_never_taken_for_empty(&w, &target, "fifo");
}

#[test]
fn h67_a_directory_holding_only_a_socket_is_never_taken_for_empty() {
    let w = World::new("socket");
    let target = w.empty_dir("socket-only");
    let _listener = std::os::unix::net::UnixListener::bind(target.join("sock")).unwrap();
    assert_never_taken_for_empty(&w, &target, "socket");
}

fn mounts_available(test: &str) -> bool {
    let ok = Command::new("sudo")
        .args(["-n", "true"])
        .output()
        .is_ok_and(|out| out.status.success());
    if !ok {
        println!("SKIPPED (needs passwordless sudo): {test}");
        eprintln!("SKIPPED (needs passwordless sudo): {test}");
    }
    ok
}

fn q(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

#[test]
fn h67_a_directory_holding_only_a_mount_is_never_taken_for_empty() {
    if !mounts_available("h67_a_directory_holding_only_a_mount_is_never_taken_for_empty") {
        return;
    }
    let w = World::new("mount");
    let target = w.empty_dir("mount-only");
    fs::create_dir_all(target.join("mnt")).unwrap();
    let user = String::from_utf8_lossy(&Command::new("id").arg("-un").output().unwrap().stdout)
        .trim()
        .to_string();
    let ckpt = |args: &str| {
        format!(
            "sudo -n -u {user} env HOME={home} {bin} {args}",
            home = q(w.base.join("home").to_str().unwrap()),
            bin = q(BIN)
        )
    };
    let script = format!(
        "mount -t tmpfs tmpfs {mnt} || exit 99
         cd {proj}
         {restore} 2>&1; echo \"RC=$?\"
         {heads} 2>&1
",
        mnt = q(target.join("mnt").to_str().unwrap()),
        proj = q(w.proj().to_str().unwrap()),
        restore = ckpt(&format!(
            "restore-files main --root {} --accept-different-root --yes",
            q(target.to_str().unwrap())
        )),
        heads = ckpt("heads --all --json"),
    );
    let output = Command::new("sudo")
        .args([
            "-n",
            "unshare",
            "--mount",
            "--propagation",
            "private",
            "/bin/sh",
            "-c",
            &script,
        ])
        .output()
        .expect("spawn sudo unshare");
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(all.contains("RC="), "{all}");
    assert!(
        !all.contains(NOTHING),
        "a mount point was taken for an empty directory:
{all}"
    );
    let rc_ok = all.contains("RC=0");
    assert!(
        !rc_ok || all.contains("pre-restore-"),
        "the restore ran over a mount and left no rescue:
{all}"
    );
}

#[test]
fn h67_an_interrupted_restore_into_an_empty_directory_does_not_point_at_a_rescue_that_was_never_made(
) {
    let w = World::new("crash");
    let target = w.empty_dir("interrupted");
    let before = w.heads_all();
    let mut crashed = Command::new(BIN);
    crashed
        .current_dir(w.proj())
        .args([
            "restore-files",
            "main",
            "--root",
            s(&target),
            "--accept-different-root",
            "--yes",
        ])
        .env("HOME", w.base.join("home"))
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", "restore:rescued-nothing-deleted");
    assert!(!crashed.output().unwrap().status.success());
    assert_eq!(
        w.heads_all(),
        before,
        "the interrupted restore made a head for nothing"
    );

    // Running it again is refused (nothing runs over an unfinished restore),
    // and the refusal says what is true: there is no rescue to recover from.
    for args in [
        vec![
            "restore-files",
            "main",
            "--root",
            s(&target),
            "--accept-different-root",
            "--yes",
        ],
        vec![
            "load",
            "main",
            "--root",
            s(&target),
            "--accept-different-root",
            "--yes",
        ],
    ] {
        let out = w.run(&args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("restore/incomplete-restore-present"),
            "{}",
            out.stderr
        );
        assert!(
            !out.stderr.contains("recorded rescue ref"),
            "points at a rescue that does not exist: {}",
            out.stderr
        );
        assert!(
            out.stderr.contains("held nothing to rescue"),
            "{}",
            out.stderr
        );
        assert!(
            out.stderr.contains("takes the tree back to empty"),
            "{}",
            out.stderr
        );
    }
}

#[test]
fn h67_the_no_rescue_sentence_is_true_when_the_directory_is_not_empty() {
    // A .git directory and an empty directory are in the tree but are not
    // something the restore replaces, so no rescue is made; the sentence must
    // not claim the directory was empty.
    let w = World::new("not-empty");
    let target = w.empty_dir("has-git");
    fs::create_dir_all(target.join(".git")).unwrap();
    fs::write(
        target.join(".git/HEAD"),
        "ref: refs/heads/main
",
    )
    .unwrap();
    fs::create_dir_all(target.join("an-empty-dir")).unwrap();
    let out = w.run(&[
        "restore-files",
        "main",
        "--root",
        s(&target),
        "--accept-different-root",
        "--yes",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!out.stdout.contains("was empty"), "{}", out.stdout);
    assert!(out.stdout.contains(NOTHING), "{}", out.stdout);
    assert!(target.join(".git/HEAD").exists() && target.join("an-empty-dir").is_dir());
}

#[test]
fn an_unfinished_restore_names_its_tree_and_says_it_blocks_every_restore_from_the_store() {
    let w = World::new("blocks-all");
    let first = w.empty_dir("t1");
    let second = w.empty_dir("t2");
    let mut crashed = Command::new(BIN);
    crashed
        .current_dir(w.proj())
        .args([
            "restore-files",
            "main",
            "--root",
            s(&first),
            "--accept-different-root",
            "--yes",
        ])
        .env("HOME", w.base.join("home"))
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", "restore:rescued-nothing-deleted");
    assert!(!crashed.output().unwrap().status.success());
    // A restore into a different tree is blocked, and the refusal says whose
    // restore it is, that the block is store-wide, and how to tell it is stale.
    let out = w.run(&[
        "restore-files",
        "main",
        "--root",
        s(&second),
        "--accept-different-root",
        "--yes",
    ]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("restore/incomplete-restore-present"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains(s(&first)),
        "does not name the tree: {}",
        out.stderr
    );
    assert!(!out.stderr.contains("into this tree"), "{}", out.stderr);
    assert!(
        out.stderr.contains("every restore from this store"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("this one is not running"),
        "{}",
        out.stderr
    );
    let json = w.run(&[
        "restore-files",
        "main",
        "--root",
        s(&second),
        "--accept-different-root",
        "--yes",
        "--json",
    ]);
    assert!(json.stdout.contains(s(&first)), "{}", json.stdout);
}
