//! HAZARDS W26: a bind link (Windows 11 24H2, `CreateBindLink`) inside a
//! project or store shows another directory or file under a name of the
//! tree's own. It is not a reparse point, so the junction refusal never saw
//! it: `save` read through it, a restore wrote and deleted through it, and
//! `gc` could remove the file behind a stale staging name. The backend now
//! checks every entry it opens against the directory's own names, so a bind
//! link is treated as a mount point (`fs/mount-boundary`): a save names it and
//! skips it, a restore that would write or delete there refuses before
//! changing anything, and nothing behind it is read or touched.
//!
//! Real bind links need an elevated token (the CI runner has one); without
//! one each test prints SKIP-LOUD, which the CI log check refuses.

#![cfg(windows)]

mod windows_common;

#[path = "../../checkpoint-fs/tests/support/bindlink.rs"]
mod bindlink;

use std::path::Path;

use bindlink::bind_or_skip;
use checkpoint_format::{parse_json, JsonValue};

fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|o| o.get(key))
}
use windows_common::{ckpt, must_succeed, read, Scratch};

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A directory outside the project, with what a crossing would read or
/// destroy.
fn outside(scratch: &Scratch) -> std::path::PathBuf {
    let outside = scratch.path("outside");
    write(&outside.join("secret.txt"), "OUTSIDE");
    write(&outside.join("f.txt"), "OUTSIDE-F");
    write(&outside.join("sub").join("deep.txt"), "DEEP");
    outside
}

fn outside_intact(outside: &Path) {
    assert_eq!(read(outside.join("secret.txt")), "OUTSIDE");
    assert_eq!(read(outside.join("f.txt")), "OUTSIDE-F");
    assert_eq!(read(outside.join("sub").join("deep.txt")), "DEEP");
    let mut names: Vec<String> = std::fs::read_dir(outside)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["f.txt", "secret.txt", "sub"]);
}

fn project(scratch: &Scratch, files: &[(&str, &str)]) -> std::path::PathBuf {
    let project = scratch.path("proj");
    for (rel, text) in files {
        write(&project.join(rel), text);
    }
    must_succeed(ckpt(&project, &["init"]));
    must_succeed(ckpt(&project, &["save", "-m", "first"]));
    project
}

/// `save` treats a directory bind link and a file bind link as it treats a
/// mount point: named in `files/mount-point-skipped`, not read.
#[test]
fn save_names_a_bind_link_as_a_mount_and_reads_nothing_behind_it() {
    let scratch = Scratch::new("bindlink-save");
    let outside = outside(&scratch);
    let project = project(&scratch, &[("a.txt", "one")]);
    std::fs::create_dir(project.join("bl")).unwrap();
    write(&project.join("virt.txt"), "placeholder");
    let Some(_dir_link) = bind_or_skip(&project.join("bl"), &outside, false) else {
        return;
    };
    let Some(_file_link) = bind_or_skip(
        &project.join("virt.txt"),
        &outside.join("secret.txt"),
        false,
    ) else {
        return;
    };
    assert_eq!(read(project.join("virt.txt")), "OUTSIDE");

    let saved = must_succeed(ckpt(&project, &["save", "-m", "second", "--json"]));
    let json = parse_json(&saved.stdout).unwrap();
    let notices = field(&json, "notices").and_then(|n| n.as_array()).unwrap();
    let skipped: Vec<&str> = notices
        .iter()
        .filter(|n| field(n, "code").and_then(|c| c.as_str()) == Some("files/mount-point-skipped"))
        .flat_map(|n| field(n, "rows").and_then(|r| r.as_array()).unwrap())
        .map(|row| field(row, "path").and_then(|p| p.as_str()).unwrap())
        .collect();
    assert_eq!(skipped, ["bl", "virt.txt"], "{}", saved.text());

    // The checkpoint holds the project's own file only: nothing behind a link.
    let diff = must_succeed(ckpt(&project, &["diff"]));
    assert!(diff.stdout.contains("1 unchanged"), "{}", diff.text());
    outside_intact(&outside);
}

/// `load`, `restore-files` and `take` that would write or delete where a
/// bind link now stands refuse up front, and nothing changes on either side.
#[test]
fn a_restore_that_would_write_through_a_bind_link_refuses_before_changing_anything() {
    let scratch = Scratch::new("bindlink-restore");
    let outside = outside(&scratch);
    let project = project(
        &scratch,
        &[
            ("a.txt", "one"),
            ("bl/f.txt", "saved-f"),
            ("bl/g.txt", "saved-g"),
            ("virt.txt", "saved-virt"),
        ],
    );
    std::fs::remove_dir_all(project.join("bl")).unwrap();
    std::fs::create_dir(project.join("bl")).unwrap();
    write(&project.join("virt.txt"), "placeholder");
    let Some(_dir_link) = bind_or_skip(&project.join("bl"), &outside, false) else {
        return;
    };
    let Some(_file_link) = bind_or_skip(
        &project.join("virt.txt"),
        &outside.join("secret.txt"),
        false,
    ) else {
        return;
    };

    for args in [
        &["load", "main", "--yes"][..],
        &["restore-files", "main", "--yes"],
        &["take", "main", "--yes", "--", "bl/f.txt"],
        &["take", "main", "--yes", "--", "virt.txt"],
    ] {
        let outcome = ckpt(&project, args);
        assert_eq!(outcome.code, 1, "{args:?}: {}", outcome.text());
        assert!(
            outcome.stderr.contains("REFUSED [fs/mount-boundary]"),
            "{args:?}: {}",
            outcome.text()
        );
        assert!(outcome.stderr.contains("bind link"), "{}", outcome.text());
        outside_intact(&outside);
    }
    // No rescue was taken and no restore is on record: one checkpoint.
    let log = must_succeed(ckpt(&project, &["log"]));
    assert_eq!(log.stdout.lines().count(), 1, "{}", log.text());
}

/// `gc` sweeps stale staging files out of the store's `tmp/`. One that is a
/// bind link to a file elsewhere is kept, and the file behind it survives.
#[test]
fn gc_keeps_a_stale_staging_name_that_is_a_bind_link_and_the_file_behind_it() {
    let scratch = Scratch::new("bindlink-gc");
    let outside = outside(&scratch);
    let project = project(&scratch, &[("a.txt", "one")]);
    let stale = project
        .join(".checkpoints")
        .join("tmp")
        .join("object-1a2b-0123456789abcdef.tmp");
    write(&stale, "x");
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400);
    for file in [&stale, &outside.join("secret.txt")] {
        std::fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    let Some(_link) = bind_or_skip(&stale, &outside.join("secret.txt"), false) else {
        return;
    };

    let gc = must_succeed(ckpt(&project, &["gc", "--yes"]));
    assert!(
        gc.stdout
            .contains("kept tmp/object-1a2b-0123456789abcdef.tmp")
            && gc.stdout.contains("fs/mount-boundary"),
        "{}",
        gc.text()
    );
    outside_intact(&outside);
}

/// A project whose own directory is a bind link is not saved.
#[test]
fn a_project_directory_that_is_a_bind_link_is_not_saved() {
    let scratch = Scratch::new("bindlink-root");
    let outside = outside(&scratch);
    let project = project(&scratch, &[("a.txt", "one")]);
    let virtual_root = scratch.path("vroot");
    std::fs::create_dir(&virtual_root).unwrap();
    let Some(_link) = bind_or_skip(&virtual_root, &project, false) else {
        return;
    };
    write(&project.join("b.txt"), "two");
    let outcome = ckpt(&virtual_root, &["save", "-m", "through the link"]);
    assert_eq!(outcome.code, 1, "{}", outcome.text());
    let log = must_succeed(ckpt(&project, &["log"]));
    assert_eq!(log.stdout.lines().count(), 1, "{}", log.text());
    outside_intact(&outside);
}
