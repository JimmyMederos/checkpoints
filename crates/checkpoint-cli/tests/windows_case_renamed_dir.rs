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

/// Issue #65 item 2 (docs/HAZARDS.md H179): restoring a checkpoint with
/// `Build/x` and `.ckptignore` `build/` over an existing ignored `build/` on
/// Windows NTFS must rescue `build/x` (without pulling ignored siblings into
/// the rescue), replace it cleanly instead of stopping mid-write, and allow
/// restoring the rescue head back over `build/x`.
#[test]
fn restoring_folded_write_over_ignored_dir_rescues_leaf_and_leaves_siblings() {
    let scratch = Scratch::new("folded-write-ignored-dir");
    let proj = scratch.path("proj");
    std::fs::create_dir_all(proj.join("Build")).unwrap();
    std::fs::write(proj.join(".ckptignore"), "build/\n").unwrap();
    std::fs::write(proj.join("Build").join("x"), "from-checkpoint").unwrap();
    std::fs::write(proj.join("keep.txt"), "kept").unwrap();
    must_succeed(ckpt(&proj, &["init"]));
    let saved = must_succeed(ckpt(&proj, &["save", "-m", "one"]));
    let id = saved.stdout.split_whitespace().nth(1).unwrap().to_string();

    // Rename `Build` -> `build` (which matches `.ckptignore`), modify `build/x`,
    // add an ignored sibling and an unignored stray.
    std::fs::rename(proj.join("Build"), proj.join("tmp-build")).unwrap();
    std::fs::rename(proj.join("tmp-build"), proj.join("build")).unwrap();
    std::fs::write(proj.join("build").join("x"), "local-precious").unwrap();
    std::fs::write(proj.join("build").join("sibling.txt"), "ignored-sibling").unwrap();
    std::fs::write(proj.join("stray.txt"), "stray").unwrap();

    let restored = must_succeed(ckpt(
        &proj,
        &["restore-files", &id, "--yes", "--confirm-unusual", "--json"],
    ));
    let json = checkpoint_format::parse_json(&restored.stdout).unwrap();
    let rescue_head = json
        .as_object()
        .and_then(|o| o.get("rescue_head"))
        .and_then(checkpoint_format::JsonValue::as_str)
        .expect("rescue_head recorded")
        .to_string();

    assert_eq!(read(proj.join("build").join("x")), "from-checkpoint");
    assert_eq!(
        read(proj.join("build").join("sibling.txt")),
        "ignored-sibling"
    );
    assert!(!proj.join("stray.txt").exists());

    // Restoring the rescue head (whose manifest names `build/x` while keeping
    // `.ckptignore` `build/`) recovers `local-precious` and keeps `sibling.txt`.
    must_succeed(ckpt(
        &proj,
        &["restore-files", &rescue_head, "--yes", "--confirm-unusual"],
    ));
    assert_eq!(read(proj.join("build").join("x")), "local-precious");
    assert_eq!(
        read(proj.join("build").join("sibling.txt")),
        "ignored-sibling"
    );

    // `take` of `Build/x` over ignored `build/x` succeeds too, once the person
    // confirms that the file `.ckptignore` names is replaced.
    let mut take = vec!["take", &id, "--yes", "--", "Build/x"];
    let refused = ckpt(&proj, &take);
    assert_eq!(refused.code, 1, "{}", refused.text());
    assert!(
        refused.stderr.contains("restore/unusual-delete-set"),
        "{}",
        refused.text()
    );
    assert_eq!(read(proj.join("build").join("x")), "local-precious");
    take.insert(3, "--confirm-unusual");
    must_succeed(ckpt(&proj, &take));
    assert_eq!(read(proj.join("build").join("x")), "from-checkpoint");
    assert_eq!(
        read(proj.join("build").join("sibling.txt")),
        "ignored-sibling"
    );
}
