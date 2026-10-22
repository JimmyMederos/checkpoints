//! A destination directory that differs from the checkpoint only by case
//! (docs/HAZARDS.md W17; PR #3 review 3, item 2). `Sub/f.txt` is saved, `Sub` is
//! renamed to `SUB`: on NTFS it is the same directory. The restore used to
//! compare whole paths, so it deleted `SUB/f.txt`, wrote `Sub/f.txt` into the
//! existing `SUB`, reported the same counts on every run, made a rescue of the
//! same work every time, and `diff` kept showing changes no restore could
//! remove. Real binary, real directory rename.

#![cfg(windows)]

mod windows_common;

use windows_common::{ckpt, must_succeed, names, read, Scratch};

/// `Sub/f.txt`, `Sub/g.txt`, `Sub/Deep/h.txt` saved; `Sub` renamed to `SUB`;
/// `SUB/f.txt` edited and a stray `SUB/extra.txt` added. Returns the project
/// and the id of the saved checkpoint.
fn renamed(scratch: &Scratch) -> (std::path::PathBuf, String) {
    let proj = scratch.path("proj");
    std::fs::create_dir_all(proj.join("Sub").join("Deep")).unwrap();
    std::fs::write(proj.join("Sub").join("f.txt"), "saved f").unwrap();
    std::fs::write(proj.join("Sub").join("g.txt"), "saved g").unwrap();
    std::fs::write(proj.join("Sub").join("Deep").join("h.txt"), "saved h").unwrap();
    must_succeed(ckpt(&proj, &["init"]));
    let saved = must_succeed(ckpt(&proj, &["save", "-m", "one"]));
    let id = saved.stdout.split_whitespace().nth(1).unwrap().to_string();
    // A rename that changes only the case needs a step through another name.
    std::fs::rename(proj.join("Sub"), proj.join("tmp-sub")).unwrap();
    std::fs::rename(proj.join("tmp-sub"), proj.join("SUB")).unwrap();
    std::fs::write(proj.join("SUB").join("f.txt"), "edited f").unwrap();
    std::fs::write(proj.join("SUB").join("extra.txt"), "stray").unwrap();
    (proj, id)
}

fn spelled(proj: &std::path::Path) -> Vec<String> {
    names(proj)
        .into_iter()
        .filter(|n| n != ".checkpoints")
        .collect()
}

/// The first restore does the work; the second finds nothing to do, `diff`
/// agrees at every step, and the directory is never duplicated or renamed.
#[test]
fn a_directory_renamed_by_case_converges_in_one_restore() {
    let scratch = Scratch::new("case-dir-converges");
    let (proj, id) = renamed(&scratch);

    let before = must_succeed(ckpt(&proj, &["diff", &id]));
    assert!(
        before
            .stdout
            .contains("2 file(s) differ: 1 added, 0 removed, 1 changed"),
        "{}",
        before.text()
    );
    assert!(
        before.stdout.contains("Sub/f.txt (7 -> 8 bytes)"),
        "{}",
        before.text()
    );

    let dry = must_succeed(ckpt(
        &proj,
        &["restore-files", &id, "--dry-run", "--confirm-unusual"],
    ));
    assert!(
        dry.stdout.contains("delete SUB/extra.txt"),
        "{}",
        dry.text()
    );
    assert!(dry.stdout.contains("overwrite Sub/f.txt"), "{}", dry.text());
    assert!(!dry.stdout.contains("g.txt"), "{}", dry.text());
    assert!(dry.stdout.contains("2 already match"), "{}", dry.text());

    let first = must_succeed(ckpt(
        &proj,
        &["restore-files", &id, "--yes", "--confirm-unusual"],
    ));
    assert!(
        first.stdout.contains("deleted 1 file(s), wrote 1 "),
        "{}",
        first.text()
    );
    assert!(
        first.stdout.contains("verified 2 already correct"),
        "{}",
        first.text()
    );
    assert_eq!(
        spelled(&proj),
        vec!["SUB"],
        "the directory keeps its spelling"
    );
    assert_eq!(names(&proj.join("SUB")), vec!["Deep", "f.txt", "g.txt"]);
    assert_eq!(read(proj.join("SUB").join("f.txt")), "saved f");

    let after = must_succeed(ckpt(&proj, &["diff", &id]));
    assert!(after.stdout.contains("nothing differs"), "{}", after.text());

    for round in 0..2 {
        let again = must_succeed(ckpt(&proj, &["restore-files", &id, "--yes"]));
        assert!(
            again.stdout.contains("deleted 0 file(s), wrote 0 ")
                && again.stdout.contains("verified 3 already correct"),
            "round {round}\n{}",
            again.text()
        );
        assert_eq!(spelled(&proj), vec!["SUB"]);
        let diff = must_succeed(ckpt(&proj, &["diff", &id]));
        assert!(diff.stdout.contains("nothing differs"), "{}", diff.text());
    }
}

/// `take` of a file in the renamed directory writes into it, and a second
/// `take` has nothing to write.
#[test]
fn take_through_a_directory_renamed_by_case_converges_too() {
    let scratch = Scratch::new("case-dir-take");
    let (proj, id) = renamed(&scratch);
    let first = must_succeed(ckpt(&proj, &["take", &id, "--yes", "--", "Sub/f.txt"]));
    assert!(first.stdout.contains("took 1 file(s)"), "{}", first.text());
    assert_eq!(read(proj.join("SUB").join("f.txt")), "saved f");
    assert_eq!(spelled(&proj), vec!["SUB"]);
    let second = must_succeed(ckpt(&proj, &["take", &id, "--yes", "--", "Sub/f.txt"]));
    assert!(
        second.stdout.contains("took 0 file(s)"),
        "{}",
        second.text()
    );
    assert!(
        second.stdout.contains("1 already matched"),
        "{}",
        second.text()
    );
}
