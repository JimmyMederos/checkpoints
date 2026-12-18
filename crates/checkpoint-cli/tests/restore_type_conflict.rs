//! A directory where the checkpoint records a file is refused BEFORE the first
//! delete or write, on every platform (docs/HAZARDS.md H73; PR #3 review 3,
//! item 1).
//!
//! The dry run always announced "this restore will REFUSE rather than remove a
//! tree" and "nothing was changed". The real run then deleted the unsaved
//! files under the directory and the empty subdirectories, found the directory
//! where it had to write a file, and refused (`restore/write-failed`, EISDIR
//! or EACCES), with an interrupted restore on record that blocked every later
//! verb. Real binary, real directories, the same on Linux and Windows.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

struct World {
    base: PathBuf,
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Out {
    fn text(&self) -> String {
        format!("exit {}\n{}{}", self.code, self.stdout, self.stderr)
    }
}

impl World {
    fn new(tag: &str) -> World {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "ckpt-typeconflict-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(base.join("home/proj")).unwrap();
        World { base }
    }

    fn proj(&self) -> PathBuf {
        self.base.join("home/proj")
    }

    fn run(&self, args: &[&str]) -> Out {
        let output = Command::new(env!("CARGO_BIN_EXE_ckpt"))
            .current_dir(self.proj())
            .args(args)
            .env("HOME", self.base.join("home"))
            .env("USERPROFILE", self.base.join("home"))
            .env_remove("CHECKPOINT_ENV_KEY")
            .output()
            .expect("spawn ckpt");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    fn ok(&self, args: &[&str]) -> Out {
        let out = self.run(args);
        assert_eq!(out.code, 0, "{args:?}\n{}", out.text());
        out
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.base);
    }
}

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// The checkpoint holds the FILE `README`; the tree has a DIRECTORY (spelled
/// `dir_name`, which on Windows may differ from `README` by case) holding
/// unsaved files and empty-after-delete subdirectories.
fn world_with_directory_in_the_way(tag: &str, dir_name: &str) -> World {
    let world = World::new(tag);
    let proj = world.proj();
    std::fs::write(proj.join("README"), "the saved readme").unwrap();
    std::fs::write(proj.join("keep.txt"), "saved keep").unwrap();
    world.ok(&["init"]);
    world.ok(&["save", "-m", "one"]);

    std::fs::remove_file(proj.join("README")).unwrap();
    let dir = proj.join(dir_name);
    std::fs::create_dir_all(dir.join("n")).unwrap();
    std::fs::write(dir.join("unsaved"), "UNSAVED WORK").unwrap();
    std::fs::write(dir.join("n").join("deep"), "UNSAVED DEEP").unwrap();
    // A saved file edited since, so that a half-done restore would show.
    std::fs::write(proj.join("keep.txt"), "edited keep").unwrap();
    world
}

fn assert_nothing_changed(world: &World, dir_name: &str, args: &[&str], out: &Out) {
    let proj = world.proj();
    let dir = proj.join(dir_name);
    assert_eq!(
        read(dir.join("unsaved")),
        "UNSAVED WORK",
        "{args:?} deleted an unsaved file\n{}",
        out.text()
    );
    assert_eq!(read(dir.join("n").join("deep")), "UNSAVED DEEP", "{args:?}");
    assert_eq!(read(proj.join("keep.txt")), "edited keep", "{args:?}");
    assert!(
        !proj
            .join(".checkpoints/restore/restore-intent.json")
            .exists(),
        "{args:?} left an interrupted restore on record\n{}",
        out.text()
    );
    let heads = world.ok(&["heads", "--all"]);
    assert!(
        !heads.stdout.contains("pre-restore"),
        "{args:?} made a rescue head for a restore that never started\n{}",
        heads.text()
    );
}

const DRY_RUNS: [&[&str]; 3] = [
    &["restore-files", "main", "--dry-run"],
    &["load", "main", "--dry-run"],
    &["take", "main", "--dry-run", "--", "README"],
];

const REAL_RUNS: [&[&str]; 3] = [
    &["restore-files", "main", "--yes", "--confirm-unusual"],
    &["load", "main", "--yes", "--confirm-unusual"],
    &["take", "main", "--yes", "--confirm-unusual", "--", "README"],
];

fn check_refuses_before_changing_anything(world: &World, dir_name: &str, verbs: &[&[&str]]) {
    for args in verbs {
        let out = world.run(args);
        assert_eq!(out.code, 1, "{args:?}\n{}", out.text());
        assert!(
            out.stderr.contains("restore/directory-in-the-way"),
            "{args:?}\n{}",
            out.text()
        );
        assert!(out.stderr.contains("README"), "{args:?}\n{}", out.text());
        assert!(
            out.stderr.contains("nothing was changed"),
            "{args:?}\n{}",
            out.text()
        );
        assert_nothing_changed(world, dir_name, args, &out);
    }
    // The store is not wedged: save still works, and records the unsaved work.
    world.ok(&["save", "-m", "after the refusals"]);
}

/// H73, same spelling: `README` is a directory on disk, a file in the
/// checkpoint. The real run used to delete the unsaved files under it first.
#[test]
fn a_directory_where_the_checkpoint_has_a_file_is_refused_before_any_delete() {
    let world = world_with_directory_in_the_way("same", "README");
    check_refuses_before_changing_anything(&world, "README", &REAL_RUNS);
}

/// The dry run said "REFUSE" and "nothing was changed" and exited 0; it now
/// refuses the way the real run does.
#[test]
fn the_dry_run_refuses_what_the_real_run_refuses() {
    let world = world_with_directory_in_the_way("dry", "README");
    check_refuses_before_changing_anything(&world, "README", &DRY_RUNS);
}

/// H73 on Windows, where `readme/` and `README` are one name.
#[cfg(windows)]
#[test]
fn a_directory_that_differs_only_by_case_is_refused_before_any_delete() {
    for (tag, verbs) in [("case-real", &REAL_RUNS), ("case-dry", &DRY_RUNS)] {
        let world = world_with_directory_in_the_way(tag, "readme");
        check_refuses_before_changing_anything(&world, "readme", verbs);
    }
}

/// A restore with nothing in the way still runs: the check refuses only what
/// the announcement says will be refused.
#[test]
fn a_restore_with_no_directory_in_the_way_still_completes() {
    let world = world_with_directory_in_the_way("clear", "README");
    let proj = world.proj();
    std::fs::remove_file(proj.join("README").join("unsaved")).unwrap();
    std::fs::remove_file(proj.join("README").join("n").join("deep")).unwrap();
    std::fs::remove_dir(proj.join("README").join("n")).unwrap();
    std::fs::remove_dir(proj.join("README")).unwrap();
    world.ok(&["restore-files", "main", "--yes"]);
    assert_eq!(read(proj.join("README")), "the saved readme");
    assert_eq!(read(proj.join("keep.txt")), "saved keep");
}

/// The announcement says "a/b will NOT be written" when a FILE stands where the
/// directory `a` belongs, but the restore deletes that file (it is not in the
/// checkpoint) and then writes `a/b`: it works, and measured so on both
/// platforms. The up-front check must not refuse it.
#[test]
fn a_file_where_a_parent_directory_belongs_is_replaced_by_the_restore() {
    let world = World::new("parentfile");
    let proj = world.proj();
    std::fs::create_dir_all(proj.join("a")).unwrap();
    std::fs::write(proj.join("a").join("b"), "saved b").unwrap();
    world.ok(&["init"]);
    let saved = world.ok(&["save", "-m", "one"]);
    let one = saved.stdout.split_whitespace().nth(1).unwrap().to_string();
    std::fs::remove_file(proj.join("a").join("b")).unwrap();
    std::fs::remove_dir(proj.join("a")).unwrap();
    std::fs::write(proj.join("a"), "a file now").unwrap();
    world.ok(&["save", "-m", "two"]);

    world.ok(&["restore-files", &one, "--yes", "--confirm-unusual"]);
    assert_eq!(read(proj.join("a").join("b")), "saved b");
}

/// A scoped `take` has no deletes, so a link standing where a parent
/// directory belongs is not cleared by anything: the write under it is refused
/// for good. It used to be found only after the earlier selection had been
/// written; it is now found before the first write.
#[cfg(unix)]
#[test]
fn a_symlinked_parent_is_refused_before_the_other_files_are_written() {
    let world = World::new("linkparent");
    let proj = world.proj();
    std::fs::create_dir_all(proj.join("a")).unwrap();
    std::fs::write(proj.join("a").join("b"), "saved b").unwrap();
    std::fs::write(proj.join("0first.txt"), "saved first").unwrap();
    world.ok(&["init"]);
    let saved = world.ok(&["save", "-m", "one"]);
    let one = saved.stdout.split_whitespace().nth(1).unwrap().to_string();
    std::fs::remove_file(proj.join("a").join("b")).unwrap();
    std::fs::remove_dir(proj.join("a")).unwrap();
    let outside = world.base.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, proj.join("a")).unwrap();
    std::fs::write(proj.join("0first.txt"), "edited first").unwrap();

    for args in [
        vec!["take", &one, "--dry-run", "--", "0first.txt", "a/b"],
        vec!["take", &one, "--yes", "--", "0first.txt", "a/b"],
    ] {
        let out = world.run(&args);
        assert_eq!(out.code, 1, "{args:?}\n{}", out.text());
        assert!(out.stderr.contains("nothing was changed"), "{}", out.text());
        assert_eq!(read(proj.join("0first.txt")), "edited first", "{args:?}");
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
        assert!(!proj
            .join(".checkpoints/restore/restore-intent.json")
            .exists());
    }
}

/// On Windows the file `README` is the same name as the directory `readme/`
/// the checkpoint needs, and the restore deletes it (it is not in the
/// checkpoint) before writing under it, so the up-front check must read the
/// delete as clearing the way, exactly as it does for `a` and `a/b`. Found by
/// the reviewer's `casetype.sh` after the first version of H73 refused it.
#[cfg(windows)]
#[test]
fn a_file_that_differs_by_case_from_a_needed_directory_is_replaced_by_the_restore() {
    let world = World::new("parentfile-case");
    let proj = world.proj();
    std::fs::create_dir_all(proj.join("readme")).unwrap();
    std::fs::write(proj.join("readme").join("x"), "saved x").unwrap();
    std::fs::write(proj.join("readme").join("y"), "saved y").unwrap();
    world.ok(&["init"]);
    let saved = world.ok(&["save", "-m", "one"]);
    let one = saved.stdout.split_whitespace().nth(1).unwrap().to_string();
    std::fs::remove_file(proj.join("readme").join("x")).unwrap();
    std::fs::remove_file(proj.join("readme").join("y")).unwrap();
    std::fs::remove_dir(proj.join("readme")).unwrap();
    std::fs::write(proj.join("README"), "a file now").unwrap();
    world.ok(&["save", "-m", "two"]);

    for flag in ["--dry-run", "--yes"] {
        world.ok(&["restore-files", &one, flag, "--confirm-unusual"]);
    }
    assert_eq!(read(proj.join("readme").join("x")), "saved x");
    assert_eq!(read(proj.join("readme").join("y")), "saved y");
}
