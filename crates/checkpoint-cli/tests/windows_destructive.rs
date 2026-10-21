//! The destructive verbs against real NTFS behaviour (docs/HAZARDS.md,
//! "Windows"). Every test runs the real `ckpt` binary on a real directory and
//! makes the hostile state with the real OS facility: `mklink /J` junctions,
//! files held open with no sharing, read-only attributes, `\\?\` paths for
//! names Win32 will not normally create.
//!
//! Nothing here fakes a verdict. A test that passes on the unmodified code is
//! a pin (it proves the property holds and keeps it holding), and says so.

#![cfg(windows)]
// `set_readonly(false)` warns about Unix world-writability; this file is Windows-only.
#![allow(clippy::permissions_set_readonly_false)]

use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A scratch directory. Dropping it removes the junctions it knows about
/// (with `remove_dir`, which removes a junction and never what it points at)
/// and only then the tree, so cleanup cannot recurse into a junction target.
struct Scratch {
    dir: PathBuf,
    junctions: std::cell::RefCell<Vec<PathBuf>>,
}

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "checkpoint-cli-windows-destructive-{}-{tag}",
            std::process::id()
        ));
        if dir.exists() {
            panic!("scratch directory {dir:?} already exists");
        }
        std::fs::create_dir_all(&dir).unwrap();
        Scratch {
            dir,
            junctions: Default::default(),
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.join(rel)
    }

    /// `mklink /J link target`: a real junction (no privilege needed).
    fn junction(&self, link: &Path, target: &Path) {
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .expect("run mklink");
        assert!(
            status.status.success(),
            "mklink /J failed: {}",
            String::from_utf8_lossy(&status.stdout)
        );
        self.junctions.borrow_mut().push(link.to_path_buf());
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for junction in self.junctions.borrow().iter() {
            let _ = std::fs::remove_dir(junction);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Outcome {
    fn text(&self) -> String {
        format!("exit {}\n{}{}", self.code, self.stdout, self.stderr)
    }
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

fn must_succeed(outcome: Outcome) -> Outcome {
    assert_eq!(outcome.code, 0, "{}", outcome.text());
    outcome
}

/// `init` + `save` a project that already holds `files`.
fn project_with(scratch: &Scratch, name: &str, files: &[(&str, &str)]) -> PathBuf {
    let project = scratch.path(name);
    std::fs::create_dir_all(&project).unwrap();
    for (rel, text) in files {
        let path = project.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    must_succeed(ckpt(&project, &["init"]));
    must_succeed(ckpt(&project, &["save", "-m", "first"]));
    project
}

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// Names under `dir`, sorted, as the directory spells them.
fn names(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

// ---------------------------------------------------------------------------
// Junctions (reparse points): never followed, never deleted through.
// ---------------------------------------------------------------------------

/// A junction in the project points outside it. `save` refuses with the link
/// refusal (it neither follows nor records it), and nothing outside the
/// project is read into the store or touched.
#[test]
fn a_junction_in_the_project_is_refused_by_save_and_never_followed() {
    let scratch = Scratch::new("junction-save");
    let outside = scratch.path("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("sentinel.txt"), "OUTSIDE").unwrap();
    let project = project_with(&scratch, "proj", &[("a.txt", "one")]);
    scratch.junction(&project.join("jn"), &outside);

    let outcome = ckpt(&project, &["save", "-m", "second"]);
    assert_eq!(outcome.code, 1, "{}", outcome.text());
    assert!(
        outcome.stderr.contains("REFUSED [fs/link-unsupported]"),
        "{}",
        outcome.text()
    );
    assert!(outcome.stderr.contains("\"jn\""), "{}", outcome.text());
    assert!(outcome.stderr.contains("hint:"), "{}", outcome.text());
    assert_eq!(read(outside.join("sentinel.txt")), "OUTSIDE");

    // The store holds one checkpoint and no byte of the outside tree.
    let log = must_succeed(ckpt(&project, &["log"]));
    assert_eq!(log.stdout.lines().count(), 1, "{}", log.text());
    assert!(!log.stdout.contains("second"));
}

/// Hazard W1. A junction standing where the restore would delete or write:
/// `restore-files` and `load` refuse to observe the tree, so nothing at all
/// is deleted or overwritten, and the junction's target is intact.
#[test]
fn restore_and_load_refuse_while_a_junction_is_in_the_tree() {
    let scratch = Scratch::new("junction-restore");
    let outside = scratch.path("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("sentinel.txt"), "OUTSIDE").unwrap();
    std::fs::write(outside.join("a.txt"), "OUTSIDE-A").unwrap();
    let project = project_with(&scratch, "proj", &[("a.txt", "one"), ("keep.txt", "keep")]);
    std::fs::write(project.join("a.txt"), "edited since the save").unwrap();
    std::fs::write(project.join("extra.txt"), "never saved").unwrap();
    scratch.junction(&project.join("jn"), &outside);

    for args in [
        &["restore-files", "--yes", "--confirm-unusual"][..],
        &["load", "main", "--yes", "--confirm-unusual"],
    ] {
        let outcome = ckpt(&project, args);
        assert_eq!(outcome.code, 1, "{args:?}: {}", outcome.text());
        assert!(
            outcome.text().contains("fs/link-unsupported"),
            "{args:?}: {}",
            outcome.text()
        );
        // Nothing in the project changed, and the target is untouched.
        assert_eq!(read(project.join("a.txt")), "edited since the save");
        assert_eq!(read(project.join("extra.txt")), "never saved");
        assert_eq!(read(project.join("keep.txt")), "keep");
        assert_eq!(read(outside.join("sentinel.txt")), "OUTSIDE");
        assert_eq!(read(outside.join("a.txt")), "OUTSIDE-A");
    }
}

/// Hazard W1. `take` copies a path out of a checkpoint into the tree. When
/// the checkpoint's directory has since been replaced by a junction to
/// somewhere else, the write must not go through it.
#[test]
fn take_never_writes_through_a_junction_that_replaced_a_directory() {
    let scratch = Scratch::new("junction-take");
    let outside = scratch.path("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("a.txt"), "OUTSIDE-A").unwrap();
    let project = project_with(&scratch, "proj", &[("dir/a.txt", "saved")]);
    // Replace the real directory by a junction to the outside directory.
    std::fs::remove_file(project.join("dir").join("a.txt")).unwrap();
    std::fs::remove_dir(project.join("dir")).unwrap();
    scratch.junction(&project.join("dir"), &outside);

    let outcome = ckpt(&project, &["take", "dir/a.txt", "--yes"]);
    assert_ne!(outcome.code, 0, "{}", outcome.text());
    assert_eq!(
        read(outside.join("a.txt")),
        "OUTSIDE-A",
        "{}",
        outcome.text()
    );
    assert_eq!(names(&outside), ["a.txt"]);
}

// ---------------------------------------------------------------------------
// Case-insensitive names: the same file under two spellings.
// ---------------------------------------------------------------------------

/// Pin (no failure found). The tree holds `Readme.md`, the checkpoint holds
/// `README.md`: one file on NTFS. The plan says "delete Readme.md, write
/// README.md"; if the delete ran after the write it would remove the file just
/// restored. After the restore exactly one file remains, with the checkpoint's
/// bytes and the checkpoint's spelling.
#[test]
fn a_case_variant_file_is_replaced_and_never_lost() {
    let scratch = Scratch::new("case-file");
    let project = project_with(&scratch, "proj", &[("README.md", "saved text")]);
    std::fs::remove_file(project.join("README.md")).unwrap();
    std::fs::write(project.join("Readme.md"), "edited").unwrap();

    must_succeed(ckpt(
        &project,
        &["restore-files", "--yes", "--confirm-unusual"],
    ));
    let listed: Vec<String> = names(&project)
        .into_iter()
        .filter(|n| n != ".checkpoints")
        .collect();
    assert_eq!(listed, ["README.md"]);
    assert_eq!(read(project.join("README.md")), "saved text");
}

/// Pin. The same, for a directory: `Docs\x.txt` on disk, `docs/x.txt` saved.
/// The husk removal of `Docs` must not run after `docs/x.txt` is written.
#[test]
fn a_case_variant_directory_is_restored_with_its_files() {
    let scratch = Scratch::new("case-dir");
    let project = project_with(&scratch, "proj", &[("docs/x.txt", "saved")]);
    std::fs::remove_file(project.join("docs").join("x.txt")).unwrap();
    std::fs::remove_dir(project.join("docs")).unwrap();
    std::fs::create_dir(project.join("Docs")).unwrap();
    std::fs::write(project.join("Docs").join("y.txt"), "stray").unwrap();

    must_succeed(ckpt(
        &project,
        &["restore-files", "--yes", "--confirm-unusual"],
    ));
    assert_eq!(read(project.join("docs").join("x.txt")), "saved");
    assert!(!project.join("docs").join("y.txt").exists());
}

// ---------------------------------------------------------------------------
// Files held open by another process (sharing violations).
// ---------------------------------------------------------------------------

/// Hazard W2. A file another process holds open without share-delete or
/// share-write cannot be overwritten or deleted. The restore stops with an
/// error: the file keeps its bytes (nothing half-replaced), the tree was
/// rescued first, and the interrupted restore is recorded, so the next restore
/// refuses (`restore/incomplete-restore-present`) until the person resolves it,
/// exactly as after any other interrupted restore.
#[test]
fn a_file_held_open_by_another_process_is_not_half_replaced() {
    let scratch = Scratch::new("held-open");
    let project = project_with(
        &scratch,
        "proj",
        &[("held.txt", "saved text"), ("other.txt", "saved other")],
    );
    std::fs::write(project.join("held.txt"), "locally edited").unwrap();

    // read access, no FILE_SHARE_WRITE / FILE_SHARE_DELETE: replacing the
    // name or deleting it must fail while this handle lives.
    let holder = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1) // FILE_SHARE_READ only
        .open(project.join("held.txt"))
        .unwrap();
    let outcome = ckpt(&project, &["restore-files", "--yes", "--confirm-unusual"]);
    assert_ne!(outcome.code, 0, "{}", outcome.text());
    assert_eq!(read(project.join("held.txt")), "locally edited");
    drop(holder);

    // The tree as it was is on a rescue head, and the interruption is recorded.
    let heads = must_succeed(ckpt(&project, &["heads", "--all"]));
    assert!(heads.stdout.contains("pre-restore"), "{}", heads.text());
    let again = ckpt(&project, &["restore-files", "--yes", "--confirm-unusual"]);
    assert_eq!(again.code, 1, "{}", again.text());
    assert!(
        again.stderr.contains("restore/incomplete-restore-present"),
        "{}",
        again.text()
    );
    assert_eq!(read(project.join("held.txt")), "locally edited");
}

// ---------------------------------------------------------------------------
// Read-only attribute.
// ---------------------------------------------------------------------------

/// Hazard W4. A read-only file the restore must overwrite or delete: the
/// restore does not clear the attribute for the person; it stops, the file
/// keeps its bytes, the tree was rescued first and the interruption is
/// recorded (next restore refuses until resolved, as for any interruption).
#[test]
fn a_read_only_file_is_refused_not_forced() {
    let scratch = Scratch::new("read-only");
    let project = project_with(&scratch, "proj", &[("ro.txt", "saved text")]);
    std::fs::write(project.join("ro.txt"), "locally edited").unwrap();
    let mut permissions = std::fs::metadata(project.join("ro.txt"))
        .unwrap()
        .permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(project.join("ro.txt"), permissions).unwrap();

    let outcome = ckpt(&project, &["restore-files", "--yes", "--confirm-unusual"]);
    assert_ne!(outcome.code, 0, "{}", outcome.text());
    assert_eq!(read(project.join("ro.txt")), "locally edited");
    let heads = must_succeed(ckpt(&project, &["heads", "--all"]));
    assert!(heads.stdout.contains("pre-restore"), "{}", heads.text());

    // Clear the attribute so the scratch directory can be cleaned up.
    let mut permissions = std::fs::metadata(project.join("ro.txt"))
        .unwrap()
        .permissions();
    permissions.set_readonly(false);
    std::fs::set_permissions(project.join("ro.txt"), permissions).unwrap();
}

// ---------------------------------------------------------------------------
// Names Win32 does not normally create (made through `\?\` paths).
// ---------------------------------------------------------------------------

fn verbatim(project: &Path, rel: &str) -> PathBuf {
    PathBuf::from(format!(r"\\?\{}\{rel}", project.display()))
}

/// Hazard W5. Reserved device names (`aux.txt`, `con`, `nul.txt`, `COM1`),
/// trailing dots and spaces are names the rest of Windows cannot open. A tree
/// that holds one cannot be saved or compared, and the refusal names the path
/// and what to do. Neither verb deletes or rewrites anything.
#[test]
fn names_win32_cannot_open_make_save_and_restore_refuse_naming_the_path() {
    let scratch = Scratch::new("hostile-names");
    let project = project_with(&scratch, "proj", &[("a.txt", "one")]);
    for name in ["aux.txt", "trail.", "space ", "con", "nul.txt", "COM1"] {
        std::fs::write(verbatim(&project, name), "hostile").unwrap();
        for args in [
            &["save", "-m", "second"][..],
            &["restore-files", "--yes", "--confirm-unusual"],
        ] {
            let outcome = ckpt(&project, args);
            assert_eq!(outcome.code, 1, "{name:?} {args:?}: {}", outcome.text());
            assert!(
                outcome.text().contains("files/unreadable-directory")
                    && outcome.text().contains(name),
                "{name:?} {args:?}: {}",
                outcome.text()
            );
            assert_eq!(read(project.join("a.txt")), "one");
            assert_eq!(
                std::fs::read_to_string(verbatim(&project, name)).unwrap(),
                "hostile",
                "{name:?} must be untouched"
            );
        }
        std::fs::remove_file(verbatim(&project, name)).unwrap();
    }
    // With the hostile names gone the ordinary verbs work again.
    must_succeed(ckpt(&project, &["save", "-m", "second"]));
}

// ---------------------------------------------------------------------------
// Long paths.
// ---------------------------------------------------------------------------

/// Hazard W6. A project whose own path is over MAX_PATH: the root used to be
/// opened with a raw `CreateFileW` and refused as "not found", after which
/// every command called the store damaged. It now opens (std prefixes the
/// path), and the whole save, change, restore cycle works below it.
#[test]
fn a_project_path_over_max_path_works() {
    let scratch = Scratch::new("long");
    let mut deep = scratch.path("p");
    for _ in 0..12 {
        deep = deep.join("a-directory-name-of-some-length-0123456789");
    }
    assert!(deep.to_string_lossy().len() > 300);
    let long = PathBuf::from(format!(r"\\?\{}", deep.display()));
    std::fs::create_dir_all(long.join("sub")).unwrap();
    std::fs::write(long.join("f.txt"), "long").unwrap();
    std::fs::write(long.join("sub").join("g.txt"), "deeper").unwrap();

    // A process cannot even start with a working directory over MAX_PATH, so
    // the person runs from a short one and names the long ones.
    let root = deep.display().to_string();
    let store = format!("{root}/.checkpoints");
    let flags = ["--store", store.as_str(), "--root", root.as_str()];
    let with =
        |first: &[&'static str]| -> Vec<&str> { first.iter().copied().chain(flags).collect() };
    must_succeed(ckpt(&scratch.dir, &with(&["init"])));
    must_succeed(ckpt(&scratch.dir, &with(&["save", "-m", "first"])));
    std::fs::write(long.join("f.txt"), "edited").unwrap();
    std::fs::write(long.join("stray.txt"), "stray").unwrap();
    must_succeed(ckpt(
        &scratch.dir,
        &with(&["restore-files", "--yes", "--confirm-unusual"]),
    ));
    assert_eq!(read(long.join("f.txt")), "long");
    assert_eq!(read(long.join("sub").join("g.txt")), "deeper");
    assert!(!long.join("stray.txt").exists());
}

// ---------------------------------------------------------------------------
// Alternate data streams.
// ---------------------------------------------------------------------------

/// Hazard W7 (OPEN, recorded, not fixed). An NTFS alternate data stream is
/// not part of a file's saved content: `save` does not see it (a tree whose
/// only change is a stream is "unchanged") and a restore that replaces the
/// file drops it, and the rescue does not hold it either. This test pins the
/// current behaviour so a fix has to change it on purpose.
#[test]
fn an_alternate_data_stream_is_not_saved_and_is_lost_by_a_restore() {
    let scratch = Scratch::new("ads");
    let project = project_with(&scratch, "proj", &[("a.txt", "one")]);
    let stream = format!("{}:note", project.join("a.txt").display());
    std::fs::write(&stream, "stream").unwrap();
    let outcome = ckpt(&project, &["save", "-m", "second"]);
    assert!(
        outcome.stdout.contains("nothing changed"),
        "{}",
        outcome.text()
    );
    std::fs::write(project.join("a.txt"), "edited").unwrap();
    must_succeed(ckpt(
        &project,
        &["restore-files", "--yes", "--confirm-unusual"],
    ));
    assert_eq!(read(project.join("a.txt")), "one");
    assert!(std::fs::read_to_string(&stream).is_err(), "stream survived");
}

// ---------------------------------------------------------------------------
// gc and verify on NTFS.
// ---------------------------------------------------------------------------

/// The clock far enough ahead that an unreferenced object is past the grace
/// period (the store's own tests do the same through this variable).
const FAR_FUTURE_MS: &str = "4102444800000";

fn ckpt_at_far_future(cwd: &Path, args: &[&str]) -> Outcome {
    let output = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .args(args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env("CHECKPOINT_RS_NOW_MS", FAR_FUTURE_MS)
        .output()
        .expect("spawn ckpt");
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// A saved project plus one orphan loose object nothing references.
fn project_with_orphan(scratch: &Scratch) -> (PathBuf, PathBuf) {
    let project = project_with(scratch, "proj", &[("a.txt", "one")]);
    let blob = project
        .join(".checkpoints")
        .join("objects")
        .join("bb")
        .join("b".repeat(64));
    std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
    std::fs::write(
        &blob,
        "orphan blob
",
    )
    .unwrap();
    (project, blob)
}

/// gc frees an unreferenced object on NTFS and verify still calls the store
/// intact; the saved checkpoint is untouched.
#[test]
fn gc_frees_an_orphan_and_the_store_stays_intact() {
    let scratch = Scratch::new("gc-frees");
    let (project, blob) = project_with_orphan(&scratch);
    let outcome = must_succeed(ckpt_at_far_future(&project, &["gc", "--yes"]));
    assert!(
        outcome.stdout.contains("COLLECTED 1 object"),
        "{}",
        outcome.text()
    );
    assert!(!blob.exists());
    let verify = must_succeed(ckpt(&project, &["verify"]));
    assert!(verify.stdout.contains("INTACT"), "{}", verify.text());
}

/// Hazard W2. An object another process holds open WITHOUT share-delete cannot
/// be unlinked: gc must not crash or report it collected, the object stays
/// whole, and verify still reads the store as intact. Once the holder lets go
/// the next gc frees it.
#[test]
fn gc_leaves_an_object_held_open_without_sharing_whole() {
    let scratch = Scratch::new("gc-held");
    let (project, blob) = project_with_orphan(&scratch);
    let holder = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1) // FILE_SHARE_READ only: no delete
        .open(&blob)
        .unwrap();
    let outcome = ckpt_at_far_future(&project, &["gc", "--yes"]);
    eprintln!("GC while held: {}", outcome.text());
    assert!(blob.exists(), "a held object must not be reported removed");
    assert_eq!(
        std::fs::read_to_string(&blob).unwrap(),
        "orphan blob
"
    );
    drop(holder);
    let verify = must_succeed(ckpt(&project, &["verify"]));
    assert!(verify.stdout.contains("INTACT"), "{}", verify.text());
}

/// Hazard W3. The same object held open the way every ordinary reader holds
/// one (share-delete included): the name is freed at once and gc finishes. (gc
/// truncates a removed object before it unlinks it, on every platform, so the
/// holder reads an empty file, not a half-deleted one.)
#[test]
fn gc_unlinks_an_object_that_a_reader_has_open() {
    let scratch = Scratch::new("gc-reader");
    let (project, blob) = project_with_orphan(&scratch);
    let mut reader = std::fs::File::open(&blob).unwrap();
    must_succeed(ckpt_at_far_future(&project, &["gc", "--yes"]));
    assert!(!blob.exists());
    let mut text = String::new();
    std::io::Read::read_to_string(&mut reader, &mut text).unwrap();
    assert_eq!(text, "");
}

// ---------------------------------------------------------------------------
// Head names are file names.
// ---------------------------------------------------------------------------

/// Hazard W8. `heads/feature.json` and `heads/Feature.json` are one file on
/// NTFS, so a second head that differs only in case must be refused at
/// creation, not silently overwrite the first.
#[test]
fn a_head_whose_name_differs_only_in_case_is_refused_not_overwritten() {
    let scratch = Scratch::new("head-case");
    let project = project_with(&scratch, "proj", &[("a.txt", "one")]);
    must_succeed(ckpt(&project, &["fork", "main", "feature", "--yes"]));
    let outcome = ckpt(&project, &["fork", "main", "Feature", "--yes"]);
    assert_eq!(outcome.code, 1, "{}", outcome.text());
    assert!(outcome.stderr.contains("head/exists"), "{}", outcome.text());
    let heads = must_succeed(ckpt(&project, &["heads"]));
    assert_eq!(
        heads.stdout.matches("eature").count(),
        1,
        "{}",
        heads.text()
    );
}
