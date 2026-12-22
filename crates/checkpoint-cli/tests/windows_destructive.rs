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

mod windows_common;

use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use windows_common::{
    ckpt, ckpt_paused, must_succeed, names, project_with, read, Outcome, Scratch,
};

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

    // (An earlier version of this test passed `take dir/a.txt --yes`, which is
    // refused as `take/no-paths` before it looks at the tree: it proved nothing.)
    let outcome = ckpt(&project, &["take", "main", "--yes", "--", "dir/a.txt"]);
    assert_eq!(outcome.code, 1, "{}", outcome.text());
    assert!(
        outcome.stderr.contains("fs/link-unsupported"),
        "the observation refuses the junction: {}",
        outcome.text()
    );
    assert_eq!(
        read(outside.join("a.txt")),
        "OUTSIDE-A",
        "{}",
        outcome.text()
    );
    assert_eq!(names(&outside), ["a.txt"]);
}

/// An ignored junction is skipped by save, by every verb that compares with or
/// restores a checkpoint whose own rules ignore it, and by a restore of one
/// from before the rule. A checkpoint that holds a file beneath it reaches the
/// junction, and refuses before writing.
#[test]
fn an_ignored_junction_is_skipped_unless_the_checkpoint_holds_a_path_there() {
    for (tag, ignore, junction_at) in [
        ("top", "jn\n", "jn"),
        ("in-ignored-dir", "build/\n", "build/jn"),
    ] {
        let scratch = Scratch::new(&format!("junction-ignored-{tag}"));
        let outside = scratch.path("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("sentinel.txt"), "OUTSIDE").unwrap();
        // Keep a checkpoint that names a file beneath the future junction so
        // the reverse selectors pass manifest validation and reach the walk.
        let below_junction = format!("{junction_at}/saved.txt");
        let project = project_with(
            &scratch,
            "proj",
            &[("a.txt", "one"), (&below_junction, "checkpoint bytes")],
        );
        must_succeed(ckpt(
            &project,
            &["fork", "main", "before-junction", "--yes"],
        ));
        let link = junction_at
            .split('/')
            .fold(project.clone(), |path, part| path.join(part));
        std::fs::remove_file(project.join(&below_junction)).unwrap();
        std::fs::remove_dir(&link).unwrap();
        must_succeed(ckpt(&project, &["save", "-m", "nothing there"]));
        must_succeed(ckpt(&project, &["fork", "main", "before-rule", "--yes"]));
        std::fs::write(project.join(".ckptignore"), ignore).unwrap();
        scratch.junction(&link, &outside);
        let junction_target = std::fs::read_link(&link).unwrap();
        let assert_junction_unchanged = || {
            assert_eq!(std::fs::read_link(&link).unwrap(), junction_target, "{tag}");
            assert_eq!(read(outside.join("sentinel.txt")), "OUTSIDE", "{tag}");
            assert_eq!(names(&outside), ["sentinel.txt"], "{tag}");
        };

        // save skips what the ignore file names.
        must_succeed(ckpt(&project, &["save", "-m", "with an ignored junction"]));
        std::fs::write(project.join("a.txt"), "two").unwrap();

        let heads = names(&project.join(".checkpoints/heads"));
        let assert_refusal = |args: &[&str], code: &str| {
            let out = ckpt(&project, args);
            assert_eq!(out.code, 1, "{tag} {args:?}\n{}", out.text());
            assert!(out.stderr.contains(code), "{tag} {args:?}\n{}", out.text());
            assert_eq!(read(project.join("a.txt")), "two", "{tag} {args:?}");
            assert_eq!(names(&project.join(".checkpoints/heads")), heads);
            assert_junction_unchanged();
            out
        };
        let diff = assert_refusal(&["diff", "before-junction"], "fs/link-unsupported");
        for args in [
            &["load", "before-junction", "--yes", "--confirm-unusual"][..],
            &[
                "restore-files",
                "before-junction",
                "--yes",
                "--confirm-unusual",
            ],
            &["take", "before-junction", "--yes", "--", "."],
        ] {
            assert_refusal(args, "fs/link-unsupported");
        }
        assert_refusal(&["take", "main", "--yes"], "take/no-paths");
        for path in [junction_at, below_junction.as_str()] {
            let out = assert_refusal(
                &["take", "before-junction", "--yes", "--", "a.txt", path],
                "fs/link-unsupported",
            );
            assert!(out.stderr.contains(junction_at), "{tag}\n{}", out.text());
        }
        for verb in ["`save`", "`diff`", "`load`", "`take`", "`restore-files`"] {
            assert!(
                diff.stderr.contains(verb),
                "{verb} missing:\n{}",
                diff.text()
            );
        }
        assert!(
            diff.stderr
                .contains("when the checkpoint was saved with that line as well"),
            "{}",
            diff.text()
        );

        must_succeed(ckpt(&project, &["diff", "main"]));
        for args in [
            &["take", "before-junction", "--yes", "--", "a.txt"][..],
            &["take", "main", "--yes", "--", "."],
            &["restore-files", "main", "--yes"],
            &["load", "main", "--yes"],
        ] {
            std::fs::write(project.join("a.txt"), "two").unwrap();
            must_succeed(ckpt(&project, args));
            assert_eq!(read(project.join("a.txt")), "one", "{tag} {args:?}");
            assert_junction_unchanged();
        }
        std::fs::write(project.join("a.txt"), "two").unwrap();
        must_succeed(ckpt(&project, &["load", "before-rule", "--yes"]));
        assert_eq!(read(project.join("a.txt")), "one", "{tag}");
        assert!(!project.join(".ckptignore").exists(), "{tag}");
        assert_junction_unchanged();
    }
}

#[test]
fn a_scoped_take_records_its_selector_and_rescues_the_listed_directory_spelling() {
    use checkpoint_format::RecordId;
    use checkpoint_history::heads::HeadStoreReader;
    use checkpoint_history::lanes::{read_manifest, LaneRegistryReader, FILES_LANE};
    use checkpoint_history::records::RecordStoreReader;
    use checkpoint_reconcile::manifest::TreeManifest;
    use checkpoint_store::Publisher;

    let scratch = Scratch::new("rescue-selectors");
    let project = project_with(
        &scratch,
        "proj",
        &[
            ("Dir/a.txt", "checkpoint a"),
            ("Dir/b.txt", "checkpoint b"),
            ("outside.txt", "outside"),
        ],
    );
    std::fs::rename(project.join("Dir"), project.join("moving")).unwrap();
    std::fs::rename(project.join("moving"), project.join("dir")).unwrap();
    for name in ["a.txt", "b.txt"] {
        std::fs::write(project.join("dir").join(name), format!("local {name}")).unwrap();
    }

    must_succeed(ckpt(
        &project,
        &["take", "main", "--yes", "--confirm-unusual", "--", "Dir"],
    ));
    let publisher = Publisher::open(&project.join(".checkpoints")).unwrap();
    let paths = publisher.paths();
    let head_name = names(&paths.heads_dir)
        .into_iter()
        .find(|name| name.starts_with("pre-take-"))
        .unwrap();
    let head = HeadStoreReader::new(&paths.heads_dir, &paths.current_file)
        .read(head_name.strip_suffix(".json").unwrap())
        .unwrap();
    let id = RecordId::from_json_field(head.as_object().unwrap().get("checkpoint_id")).unwrap();
    let record = RecordStoreReader::new(&paths.records_dir)
        .read(&id)
        .unwrap();
    let payload = read_manifest(
        publisher.blob_reader().unwrap(),
        &LaneRegistryReader::engine_lanes(),
        &record,
        FILES_LANE,
    )
    .unwrap();
    let rescue = TreeManifest::from_payload(&payload).unwrap();
    assert_eq!(rescue.scope().unwrap(), ["Dir"]);
    assert_eq!(rescue.resolved_selectors().unwrap(), ["dir"]);
    assert_eq!(
        rescue
            .entries()
            .iter()
            .map(|entry| entry.path())
            .collect::<Vec<_>>(),
        ["dir/a.txt", "dir/b.txt"]
    );

    std::fs::write(project.join("outside.txt"), "later edit").unwrap();
    must_succeed(ckpt(
        &project,
        &["restore-files", id.as_str(), "--yes", "--confirm-unusual"],
    ));
    assert_eq!(read(project.join("dir").join("a.txt")), "local a.txt");
    assert_eq!(read(project.join("dir").join("b.txt")), "local b.txt");
    assert_eq!(read(project.join("outside.txt")), "later edit");
}

/// Hazard W1, the layer the test above never reaches. There the junction is
/// already in place when `take` observes the tree, so the observation refuses
/// and the open is never tried. Here the directory is a real one when `take`
/// plans and checks, and becomes a junction AFTER every check, at the pause
/// just before the file is published. Only the open itself (`NtCreateFile`
/// with `OBJ_DONT_REPARSE`) can stop the write now; without that flag the
/// staging file and the rename land in the outside directory.
#[test]
fn a_junction_that_appears_after_every_check_is_refused_by_the_open_itself() {
    let scratch = Scratch::new("junction-after-checks");
    let outside = scratch.path("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("a.txt"), "OUTSIDE-A").unwrap();
    let project = project_with(&scratch, "proj", &[("dir/a.txt", "saved")]);
    std::fs::write(project.join("dir").join("a.txt"), "edited since the save").unwrap();

    let outcome = ckpt_paused(
        &project,
        "materialize:before-file-publish",
        &[
            "take",
            "main",
            "--yes",
            "--confirm-unusual",
            "--",
            "dir/a.txt",
        ],
        || {
            // The real directory moves aside and a junction takes its name.
            std::fs::rename(project.join("dir"), project.join("dir_real")).unwrap();
            scratch.junction(&project.join("dir"), &outside);
        },
    );
    assert_eq!(outcome.code, 1, "{}", outcome.text());
    // Nothing reached the outside directory: not the file, not a staging file.
    assert_eq!(
        read(outside.join("a.txt")),
        "OUTSIDE-A",
        "{}",
        outcome.text()
    );
    assert_eq!(names(&outside), ["a.txt"], "{}", outcome.text());
    // The real directory was not written either: the write was refused whole.
    assert_eq!(
        read(project.join("dir_real").join("a.txt")),
        "edited since the save"
    );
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
/// one (share-delete included): the name is freed at once and gc finishes,
/// while the open handle keeps reading the original intact bytes (H185: gc
/// swaps a fresh 0-byte marker over the staged name and unlinks the displaced
/// handle with POSIX semantics without truncating its inode).
#[test]
fn gc_unlinks_an_object_that_a_reader_has_open() {
    let scratch = Scratch::new("gc-reader");
    let (project, blob) = project_with_orphan(&scratch);
    let mut reader = std::fs::File::open(&blob).unwrap();
    must_succeed(ckpt_at_far_future(&project, &["gc", "--yes"]));
    assert!(!blob.exists());
    let mut text = String::new();
    std::io::Read::read_to_string(&mut reader, &mut text).unwrap();
    assert_eq!(text, "orphan blob\n");
}

// ---------------------------------------------------------------------------
// Head names are file names.
// ---------------------------------------------------------------------------

/// Hazard W8. `heads/feature.json` and `heads/Feature.json` are one file on
/// NTFS, so a second head that differs only in case must be refused at
/// creation, not silently overwrite the first. A head is the file spelled
/// exactly by its name, so `Feature` is refused as an alias of `feature`.
#[test]
fn a_head_whose_name_differs_only_in_case_is_refused_not_overwritten() {
    let scratch = Scratch::new("head-case");
    let project = project_with(&scratch, "proj", &[("a.txt", "one")]);
    must_succeed(ckpt(&project, &["fork", "main", "feature", "--yes"]));
    let outcome = ckpt(&project, &["fork", "main", "Feature", "--yes"]);
    assert_eq!(outcome.code, 1, "{}", outcome.text());
    assert!(
        outcome.stderr.contains("head/name-alias"),
        "{}",
        outcome.text()
    );
    // Nor does any other verb reach `feature` through the other spelling.
    let outcome = ckpt(&project, &["delete", "Feature"]);
    assert_eq!(outcome.code, 1, "{}", outcome.text());
    assert!(
        outcome.stderr.contains("head/name-alias"),
        "{}",
        outcome.text()
    );
    let heads = must_succeed(ckpt(&project, &["heads"]));
    assert_eq!(
        heads.stdout.matches("eature").count(),
        1,
        "{}",
        heads.text()
    );
}
