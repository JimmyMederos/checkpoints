//! macOS runs `init`, `save` and the verbs that only read; every other verb
//! refuses there, early and without touching anything (`src/platform_scope.rs`).
//!
//! These run the real binary on the volume `TMPDIR` points at (CI runs them
//! on a case-insensitive and a case-sensitive APFS volume) and prove that:
//!
//! - a project can be initialised, saved twice and read back with every
//!   reading verb;
//! - every refused verb exits 1 with `cli/unsupported-on-macos`, in plain
//!   text and as the `--json` envelope, and changes nothing in the tree or
//!   the store;
//! - with `CKPT_TEST_HDIUTIL=1`, a disk image mounted inside the project is
//!   not saved as project data and the save says so
//!   (`files/mount-point-skipped`). Without it that test says SKIPPED.

#![cfg(target_os = "macos")]

use std::path::{Path, PathBuf};
use std::process::Command;

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("ckpt-mac-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

fn ckpt(cwd: &Path, args: &[&str]) -> Outcome {
    let output = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .args(args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_ENV_KEY")
        .output()
        .expect("spawn ckpt");
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn ok(cwd: &Path, args: &[&str]) -> Outcome {
    let outcome = ckpt(cwd, args);
    assert_eq!(
        outcome.code, 0,
        "{args:?}\nstdout: {}\nstderr: {}",
        outcome.stdout, outcome.stderr
    );
    outcome
}

/// Every file and directory under `dir` with its size and contents, sorted.
fn listing(dir: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let meta = std::fs::symlink_metadata(entry.path()).unwrap();
            let rel = entry
                .path()
                .strip_prefix(base)
                .unwrap()
                .display()
                .to_string();
            if meta.is_dir() {
                out.push((rel, Vec::new()));
                walk(&entry.path(), base, out);
            } else {
                out.push((rel, std::fs::read(entry.path()).unwrap_or_default()));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// A project with a store and two checkpoints on `main`.
fn saved_project(scratch: &Scratch) -> PathBuf {
    let project = scratch.0.join("project");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("README.md"), b"hello\n").unwrap();
    std::fs::write(project.join("src").join("main.rs"), b"fn main() {}\n").unwrap();
    ok(&project, &["init", "--project", "mac"]);
    ok(&project, &["save", "-m", "first"]);
    std::fs::write(project.join("README.md"), b"hello again\n").unwrap();
    ok(&project, &["save", "-m", "second"]);
    project
}

#[test]
fn init_save_and_every_reading_verb_run() {
    let scratch = Scratch::new("journey");
    let project = saved_project(&scratch);

    let log = ok(&project, &["log"]);
    assert!(log.stdout.contains("second"), "{}", log.stdout);
    assert!(log.stdout.contains("first"), "{}", log.stdout);
    ok(&project, &["heads"]);
    ok(&project, &["journal"]);
    ok(&project, &["show"]);
    ok(&project, &["graph"]);
    ok(&project, &["ids"]);
    ok(&project, &["reachability"]);
    ok(&project, &["size-report"]);
    ok(&project, &["verify"]);
    // --quick reads no contents, so it answers cannot-tell (exit 3) by
    // design, on every platform.
    let quick = ckpt(&project, &["verify", "--quick", "--json"]);
    assert_eq!(quick.code, 3, "{}", quick.stdout);
    assert!(quick.stdout.contains("\"damaged\": 0"), "{}", quick.stdout);

    // The tree matches the tip; an edit shows up in diff.
    let clean = ok(&project, &["diff", "--detail", "files"]);
    assert!(!clean.stdout.contains("README.md"), "{}", clean.stdout);
    std::fs::write(project.join("src").join("main.rs"), b"fn main() { 1; }\n").unwrap();
    let dirty = ok(&project, &["diff", "--detail", "files"]);
    assert!(dirty.stdout.contains("src/main.rs"), "{}", dirty.stdout);

    // An unchanged tree writes nothing; a changed one saves.
    let third = ok(&project, &["save", "-m", "third", "--json"]);
    assert!(
        third.stdout.contains("\"unchanged\": false"),
        "{}",
        third.stdout
    );
    let again = ok(&project, &["save", "--json"]);
    assert!(
        again.stdout.contains("\"unchanged\": true"),
        "{}",
        again.stdout
    );
}

const REFUSED: &[&[&str]] = &[
    &["load", "main"],
    &["take", "main", "--", "README.md"],
    &["restore", "main"],
    &["restore-files", "main"],
    &["materialize", "main", "out"],
    &["prove"],
    &["fork", "other"],
    &["delete", "main"],
    &["overwrite", "main"],
    &["undo"],
    &["redo"],
    &["gc"],
    &["upgrade"],
    &["ws"],
    &["ws", "new", "agent"],
    &["ws", "list"],
    &["ws", "reclaim", "agent", "--yes"],
];

#[test]
fn every_other_verb_refuses_before_touching_anything() {
    let scratch = Scratch::new("refuse");
    let project = saved_project(&scratch);
    let before = listing(&scratch.0);

    for args in REFUSED {
        let outcome = ckpt(&project, args);
        assert_eq!(outcome.code, 1, "{args:?}: {}", outcome.stderr);
        assert!(
            outcome
                .stderr
                .contains("REFUSED [cli/unsupported-on-macos]"),
            "{args:?}: {}",
            outcome.stderr
        );

        // `--json` right after the verb: after a `--` it would be a path.
        let mut json_args = vec![args[0], "--json"];
        json_args.extend_from_slice(&args[1..]);
        let json = ckpt(&project, &json_args);
        assert_eq!(json.code, 1, "{json_args:?}: {}", json.stderr);
        assert!(
            json.stdout
                .contains("\"code\": \"cli/unsupported-on-macos\""),
            "{json_args:?}: {}",
            json.stdout
        );
        assert!(
            json.stdout.contains("\"platform\": \"macos\""),
            "{json_args:?}: {}",
            json.stdout
        );
    }
    assert_eq!(
        listing(&scratch.0),
        before,
        "a refused verb changed something"
    );
}

#[test]
fn a_refused_verb_needs_no_store() {
    let scratch = Scratch::new("no-store");
    for args in REFUSED {
        let outcome = ckpt(&scratch.0, args);
        assert!(
            outcome
                .stderr
                .contains("REFUSED [cli/unsupported-on-macos]"),
            "{args:?}: {}",
            outcome.stderr
        );
    }
    assert!(
        listing(&scratch.0).is_empty(),
        "a refused verb made something"
    );
}

/// `hdiutil` on the path, run to completion.
/// One disk-image test at a time: attaching images in parallel on a slow
/// runner (Intel) took longer than a save's 30 s pause point waits.
fn one_image_test_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    static IMAGES: std::sync::Mutex<()> = std::sync::Mutex::new(());
    IMAGES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Right after a detach the disk-image helper can still be busy, and the next
/// `create` or `attach` fails with "Resource busy". That is retried a few
/// times; any other failure is not.
fn hdiutil(args: &[&str]) {
    let mut attempt = 1;
    loop {
        let output = Command::new("hdiutil")
            .args(args)
            .output()
            .expect("spawn hdiutil");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        print!("{stdout}");
        eprint!("{stderr}");
        if output.status.success() {
            return;
        }
        let busy = stderr.contains("Resource busy");
        assert!(
            busy && attempt < 5,
            "hdiutil {args:?}: {} (attempt {attempt})",
            output.status
        );
        if args.first() == Some(&"create") {
            if let Some(image) = args.last() {
                let _ = std::fs::remove_file(format!("{image}.sparseimage"));
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(2 * attempt));
        attempt += 1;
    }
}

/// Detaches the image when the test ends, however it ends.
struct Attached(PathBuf);

impl Drop for Attached {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil")
            .args(["detach", "-force"])
            .arg(&self.0)
            .status();
    }
}

#[test]
fn a_volume_mounted_inside_the_project_is_not_saved_and_save_says_so() {
    if std::env::var_os("CKPT_TEST_HDIUTIL").is_none_or(|v| v != "1") {
        println!(
            "SKIPPED a_volume_mounted_inside_the_project_is_not_saved_and_save_says_so: \
             set CKPT_TEST_HDIUTIL=1 to let it attach a disk image"
        );
        return;
    }
    let _images = one_image_test_at_a_time();
    let scratch = Scratch::new("mount");
    let project = scratch.0.join("project");
    let mnt = project.join("mnt");
    std::fs::create_dir_all(&mnt).unwrap();
    std::fs::write(project.join("README.md"), b"hello\n").unwrap();
    ok(&project, &["init", "--project", "mac-mount"]);

    let image = scratch.0.join("inner");
    let image_s = image.to_str().unwrap();
    hdiutil(&[
        "create",
        "-type",
        "SPARSE",
        "-size",
        "32m",
        "-fs",
        "APFS",
        "-volname",
        "ckptinner",
        image_s,
    ]);
    hdiutil(&[
        "attach",
        "-nobrowse",
        "-mountpoint",
        mnt.to_str().unwrap(),
        &format!("{image_s}.sparseimage"),
    ]);
    let attached = Attached(mnt.clone());
    std::fs::write(mnt.join("inner.txt"), b"another volume\n").unwrap();

    let human = ok(&project, &["save", "-m", "with a mount"]);
    let all = format!("{}{}", human.stdout, human.stderr);
    assert!(all.contains("files/mount-point-skipped"), "{all}");
    assert!(all.contains("mnt"), "{all}");
    std::fs::write(project.join("README.md"), b"hello again\n").unwrap();
    let json = ok(&project, &["save", "--json"]);
    assert!(
        json.stdout.contains("files/mount-point-skipped"),
        "{}",
        json.stdout
    );
    assert!(
        json.stdout.contains("separate-filesystem"),
        "{}",
        json.stdout
    );

    // With the volume gone, the checkpoint and the tree agree: inner.txt was
    // never project data.
    drop(attached);
    assert!(
        !mnt.join("inner.txt").exists(),
        "the image is still attached"
    );
    let diff = ok(&project, &["diff", "--detail", "files"]);
    assert!(!diff.stdout.contains("inner.txt"), "{}", diff.stdout);
}

/// A volume mounted over a listed directory AFTER the walk listed the tree
/// and before the files are read (`save:walked-before-read`): the content
/// read refuses to cross it, so its bytes never enter a checkpoint under the
/// listed directory's names. A live restore authority also refuses the
/// mounted path through the handle it acquired before the mount.
#[test]
fn a_volume_mounted_after_the_listing_is_never_read() {
    if std::env::var_os("CKPT_TEST_HDIUTIL").is_none_or(|v| v != "1") {
        println!(
            "SKIPPED a_volume_mounted_after_the_listing_is_never_read: \
             set CKPT_TEST_HDIUTIL=1 to let it attach a disk image"
        );
        return;
    }
    let _images = one_image_test_at_a_time();
    let scratch = Scratch::new("late-mount");
    let project = scratch.0.join("project");
    let sub = project.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("notes.txt"), b"the project's own notes\n").unwrap();
    std::fs::write(project.join("README.md"), b"hello\n").unwrap();
    ok(&project, &["init", "--project", "mac-late-mount"]);

    // An image holding its own sub/notes.txt-shaped file.
    let image = scratch.0.join("late");
    let image_s = image.to_str().unwrap();
    let staging = scratch.0.join("fill");
    std::fs::create_dir_all(&staging).unwrap();
    hdiutil(&[
        "create", "-type", "SPARSE", "-size", "32m", "-fs", "APFS", "-volname", "ckptlate", image_s,
    ]);
    let sparse = format!("{image_s}.sparseimage");
    hdiutil(&[
        "attach",
        "-nobrowse",
        "-mountpoint",
        staging.to_str().unwrap(),
        &sparse,
    ]);
    std::fs::write(staging.join("notes.txt"), b"IMAGE BYTES\n").unwrap();
    hdiutil(&["detach", staging.to_str().unwrap()]);

    let rooted = checkpoint_fs::PlatformRootedDir::open(&project).unwrap();
    let authority = checkpoint_reconcile::LiveTreeAuthority::from_rooted(rooted, &project).unwrap();
    let own_notes = Some(checkpoint_format::sha256_hex(b"the project's own notes\n"));
    assert_eq!(
        authority.hash_file_observed("sub/notes.txt").unwrap(),
        own_notes
    );

    let signal = scratch.0.join("paused");
    let release = scratch.0.join("go");
    let child = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .args(["save", "-m", "late mount"])
        .current_dir(&project)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", "save:walked-before-read")
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn ckpt save");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(25);
    while !signal.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "save never reached save:walked-before-read"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    hdiutil(&[
        "attach",
        "-nobrowse",
        "-mountpoint",
        sub.to_str().unwrap(),
        &sparse,
    ]);
    let attached = Attached(sub.clone());
    assert_eq!(
        std::fs::read(sub.join("notes.txt")).unwrap(),
        b"IMAGE BYTES\n",
        "the image is not mounted over sub"
    );
    let mounted_hash = authority.hash_file_observed("sub/notes.txt");
    std::fs::write(&release, b"").unwrap();
    let output = child.wait_with_output().expect("wait for ckpt save");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_ne!(
        output.status.code(),
        Some(0),
        "the save read through a mount that appeared after the listing\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stderr.contains("mount-boundary") || stderr.contains("mount point"),
        "stdout: {stdout}\nstderr: {stderr}"
    );

    // Nothing was recorded: with the image gone, the project saves its own
    // notes.
    drop(attached);
    let blocked = mounted_hash.expect_err("the live restore authority read through the mount");
    assert_eq!(blocked.code, "fs/mount-boundary", "{blocked}");
    assert_eq!(
        authority.hash_file_observed("sub/notes.txt").unwrap(),
        own_notes
    );
    let log = ckpt(&project, &["log"]);
    assert!(!log.stdout.contains("late mount"), "{}", log.stdout);
    ok(&project, &["save", "-m", "after"]);
    let diff = ok(&project, &["diff", "--detail", "files"]);
    assert!(!diff.stdout.contains("notes.txt"), "{}", diff.stdout);
}

/// On a volume that folds case, `--store .CHECKPOINTS` opens the store
/// `.checkpoints`; the save must still leave the store out (it is excluded
/// by identity, not only by its spelling).
#[test]
fn a_store_named_in_another_case_is_not_saved() {
    let scratch = Scratch::new("store-case");
    std::fs::write(scratch.0.join("Probe"), b"").unwrap();
    let folds = scratch.0.join("PROBE").exists();
    std::fs::remove_file(scratch.0.join("Probe")).unwrap();
    if !folds {
        // A case-sensitive volume: `.CHECKPOINTS` is another directory, so
        // there is nothing to prove here (the other volume proves it).
        return;
    }
    let project = saved_project(&scratch);
    std::fs::write(project.join("README.md"), b"changed\n").unwrap();
    ok(
        &project,
        &[
            "save",
            "--store",
            ".CHECKPOINTS",
            "--root",
            ".",
            "-m",
            "aliased",
        ],
    );
    // The last two checkpoints' file lists differ by README.md only. (A
    // diff against the working tree would not show a captured store: the
    // tree observation leaves the store out of both sides.)
    let log = ok(&project, &["log"]);
    let serials: Vec<&str> = log
        .stdout
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .take(2)
        .collect();
    let diff = ok(
        &project,
        &["diff", serials[1], serials[0], "--detail", "files"],
    );
    assert!(diff.stdout.contains("README.md"), "{}", diff.stdout);
    assert!(
        !diff.stdout.to_lowercase().contains(".checkpoints"),
        "the store was saved: {}",
        diff.stdout
    );
}

/// Readers take a head by its exact spelling too: on a volume that folds
/// case, `show MAIN` and `log MAIN` refuse `head/name-alias` instead of
/// reporting head `main` under the name `MAIN`.
#[test]
fn a_head_named_in_another_case_is_not_read_as_another_head() {
    let scratch = Scratch::new("head-case");
    std::fs::write(scratch.0.join("Probe"), b"").unwrap();
    let folds = scratch.0.join("PROBE").exists();
    std::fs::remove_file(scratch.0.join("Probe")).unwrap();
    let project = saved_project(&scratch);
    for args in [&["show", "MAIN"][..], &["log", "MAIN"]] {
        let outcome = ckpt(&project, args);
        assert_ne!(outcome.code, 0, "{args:?}: {}", outcome.stdout);
        if folds {
            assert!(
                outcome.stderr.contains("head/name-alias"),
                "{args:?}: {}",
                outcome.stderr
            );
        }
    }
    ok(&project, &["show", "main"]);
}

/// Names in a directory, sorted (a mounted volume's own entries included).
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A volume mounted inside the STORE (over `tmp/`, where blobs are staged,
/// or `cache/`, where the stat cache is written) receives nothing: every
/// store authority refuses to cross a mount on macOS. Staging refuses the
/// save; the cache, being optional, is simply not written.
#[test]
fn a_volume_mounted_inside_the_store_is_never_written() {
    if std::env::var_os("CKPT_TEST_HDIUTIL").is_none_or(|v| v != "1") {
        println!(
            "SKIPPED a_volume_mounted_inside_the_store_is_never_written: \
             set CKPT_TEST_HDIUTIL=1 to let it attach a disk image"
        );
        return;
    }
    let _images = one_image_test_at_a_time();
    let scratch = Scratch::new("store-mount");
    let project = saved_project(&scratch);
    let image = scratch.0.join("trap");
    let image_s = image.to_str().unwrap();
    hdiutil(&[
        "create", "-type", "SPARSE", "-size", "32m", "-fs", "APFS", "-volname", "ckpttrap", image_s,
    ]);
    let sparse = format!("{image_s}.sparseimage");
    for (member, round) in [("tmp", "one"), ("cache", "two")] {
        let dir = project.join(".checkpoints").join(member);
        std::fs::create_dir_all(&dir).unwrap();
        hdiutil(&[
            "attach",
            "-nobrowse",
            "-mountpoint",
            dir.to_str().unwrap(),
            &sparse,
        ]);
        let attached = Attached(dir.clone());
        let before = names_in(&dir);
        std::fs::write(project.join("README.md"), format!("round {round}\n")).unwrap();
        let outcome = ckpt(&project, &["save", "-m", round]);
        assert_eq!(
            names_in(&dir),
            before,
            "save wrote into a volume mounted over .checkpoints/{member}: {}{}",
            outcome.stdout,
            outcome.stderr
        );
        // Staging needs `tmp/`, so a volume over it refuses the save. The
        // stat cache is optional: a volume over `cache/` only means this
        // save neither reads nor writes it, and the save still publishes.
        if member == "tmp" {
            assert_ne!(outcome.code, 0, "{}", outcome.stdout);
            assert!(
                outcome.stderr.contains("mount-boundary") || outcome.stderr.contains("mount point"),
                "{}",
                outcome.stderr
            );
        } else {
            assert_eq!(outcome.code, 0, "{}{}", outcome.stdout, outcome.stderr);
            let log = ckpt(&project, &["log"]);
            assert!(log.stdout.contains(round), "{}", log.stdout);
        }
        drop(attached);
    }
}

/// A store under the account's home: on macOS `/Users` is a firmlink from
/// the sealed system volume into the data volume, so the path init walks
/// from `/` crosses a mount on its way. Init enters the directories the path
/// names whatever they are mounted on (only a directory it creates itself
/// must not be a mount), and save then works there. With
/// `CKPT_TEST_WRITE_HOME=1` it uses a scratch directory in `$HOME` (removed
/// afterwards); without it the test says SKIPPED.
#[test]
fn a_project_under_the_home_firmlink_initialises_and_saves() {
    if std::env::var_os("CKPT_TEST_WRITE_HOME").is_none_or(|v| v != "1") {
        println!(
            "SKIPPED a_project_under_the_home_firmlink_initialises_and_saves: \
             set CKPT_TEST_WRITE_HOME=1 to let it write a scratch directory in $HOME"
        );
        return;
    }
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
    let scratch = Scratch(home.join(format!(".ckpt-mac-test-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&scratch.0);
    let project = scratch.0.join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("README.md"), b"hello\n").unwrap();
    ok(&project, &["init", "--project", "home"]);
    ok(&project, &["save", "-m", "in home"]);
    let log = ok(&project, &["log"]);
    assert!(log.stdout.contains("in home"), "{}", log.stdout);
    // A store named by an absolute path in a directory init has to create.
    let elsewhere = scratch.0.join("new").join("deeper").join(".checkpoints");
    ok(
        &project,
        &[
            "init",
            "--project",
            "home",
            "--store",
            elsewhere.to_str().unwrap(),
        ],
    );
    assert!(elsewhere.is_dir());
}

#[test]
fn discovery_refuses_the_account_home_store_with_an_unrelated_home() {
    if std::env::var_os("CKPT_TEST_WRITE_HOME").is_none_or(|v| v != "1") {
        println!(
            "SKIPPED discovery_refuses_the_account_home_store_with_an_unrelated_home: \
             set CKPT_TEST_WRITE_HOME=1 to allow the temporary home store"
        );
        return;
    }

    use checkpoint_fs::account::{effective_uid, home_from_directory_service};
    let home = home_from_directory_service(effective_uid().unwrap())
        .expect("the effective user has a directory-service home");
    let store_path = home.join(".checkpoints");
    match std::fs::create_dir(&store_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            println!(
                "SKIPPED discovery_refuses_the_account_home_store_with_an_unrelated_home: \
                 the account already has a .checkpoints entry"
            );
            return;
        }
        Err(error) => panic!("could not create a temporary home store: {error}"),
    }
    let store = Scratch(store_path);
    ok(&home, &["init", "--project", "account-home"]);

    let project = home.join(format!(".ckpt-mac-discovery-{}", std::process::id()));
    std::fs::create_dir(&project).unwrap();
    let project = Scratch(project);
    std::fs::write(project.0.join("README.md"), b"an uninitialised project\n").unwrap();
    let unrelated = Scratch::new("unrelated-home");
    let before = (
        listing(&store.0),
        listing(&project.0),
        listing(&unrelated.0),
    );

    // Limit the capture to the fixture even if discovery regresses.
    let output = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .args(["save", "--root", ".", "--json"])
        .current_dir(&project.0)
        .env("HOME", &unrelated.0)
        .env_remove("USERPROFILE")
        .env_remove("HOMEDRIVE")
        .env_remove("HOMEPATH")
        .env_remove("CHECKPOINT_ENV_KEY")
        .output()
        .expect("spawn ckpt");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("cli/discovered-home"), "{stderr}");
    assert_eq!(
        before,
        (
            listing(&store.0),
            listing(&project.0),
            listing(&unrelated.0)
        )
    );
}
