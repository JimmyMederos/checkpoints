//! End-to-end regressions for issue #64: consequence reporting and recovery
//! after file, symlink, directory, and special-file swaps.

#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::process::Command;

use checkpoint_format::JsonValue;

use super::resolve::{
    code_of, files, phase, rescues_made_since, some_rescue_holds, write, LOAD_YES,
};
use super::support::{json, run, run_crash, run_paused, Outcome, TempDir};

const RECORD: &str = ".checkpoints/restore/restore-intent.json";

fn field<'a>(value: &'a JsonValue, path: &[&str]) -> &'a JsonValue {
    let mut at = value;
    for key in path {
        at = at
            .as_object()
            .and_then(|obj| obj.get(key))
            .unwrap_or_else(|| panic!("missing {path:?} in {value:?}"));
    }
    at
}

fn init_and_save(temp: &TempDir, message: &str) -> String {
    if !temp.0.join(".checkpoints").exists() {
        let init = run(&temp.0, &["init", "--project", "swaps"]);
        assert_eq!(init.code, 0, "{}", init.stderr);
    }
    let save = run(
        &temp.0,
        &[
            "save",
            "--root",
            "./work",
            "--store",
            ".checkpoints",
            "-m",
            message,
        ],
    );
    assert_eq!(save.code, 0, "{}{}", save.stdout, save.stderr);
    let shown = run(&temp.0, &["heads", "--json"]);
    assert_eq!(shown.code, 0, "{}", shown.stderr);
    let doc = json(&shown);
    let heads = field(&doc, &["heads"]).as_array().unwrap();
    heads
        .iter()
        .find(|h| {
            h.as_object()
                .and_then(|o| o.get("name"))
                .and_then(JsonValue::as_str)
                == Some("main")
        })
        .and_then(|h| h.as_object())
        .and_then(|o| o.get("checkpoint_id"))
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string()
}

fn assert_ok(out: &Outcome, what: &str) {
    assert_eq!(
        out.code, 0,
        "{what}:\nstdout: {}\nstderr: {}",
        out.stdout, out.stderr
    );
}

#[cfg(unix)]
fn mkfifo(path: &Path) {
    let status = Command::new("mkfifo").arg(path).status().expect("mkfifo");
    assert!(status.success(), "mkfifo failed for {}", path.display());
}

// ---------------------------------------------------------------------------
// Item 1: symlink over a regular file (or different-target symlink) is an
// Overwrite, never a harmless relink.
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn symlink_over_regular_file_and_different_link_reported_as_overwrite() {
    let temp = TempDir::new("swap-item1");
    let work = temp.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    write(&temp, "keep.txt", "keep\n");
    std::os::unix::fs::symlink("target_a", work.join("ln")).unwrap();
    std::os::unix::fs::symlink("target_same", work.join("same")).unwrap();
    init_and_save(&temp, "with-links");

    // Replace symlink `ln` with a 4096-byte regular file.
    std::fs::remove_file(work.join("ln")).unwrap();
    let payload = "x".repeat(4096);
    std::fs::write(work.join("ln"), &payload).unwrap();

    // restore-files --dry-run --json must count 1 overwrite of 4096 bytes.
    let dry_json = run(
        &temp.0,
        &[
            "restore-files",
            "main",
            "--root",
            "./work",
            "--dry-run",
            "--json",
        ],
    );
    assert_ok(&dry_json, "restore-files dry-run json");
    let doc = json(&dry_json);
    assert_eq!(
        field(&doc, &["announcement", "overwrite_count"]).as_int(),
        Some(1),
        "{}",
        dry_json.stdout
    );
    assert_eq!(
        field(&doc, &["announcement", "overwrite_bytes"]).as_int(),
        Some(4096),
        "{}",
        dry_json.stdout
    );
    assert_eq!(
        field(&doc, &["announcement", "relink_count"]).as_int(),
        Some(1),
        "same-target link stays a relink: {}",
        dry_json.stdout
    );

    // restore-files --dry-run text must report OVERWRITE and "replaced by a link",
    // never "? bytes restored" or "a link replaced by a file".
    let dry_text = run(
        &temp.0,
        &["restore-files", "main", "--root", "./work", "--dry-run"],
    );
    assert_ok(&dry_text, "restore-files dry-run text");
    assert!(
        dry_text.stdout.contains("OVERWRITE 1 file(s), 4096 bytes"),
        "{}",
        dry_text.stdout
    );
    assert!(
        dry_text
            .stdout
            .contains("overwrite ln (4096 bytes lost, replaced by a link)"),
        "{}",
        dry_text.stdout
    );
    assert!(!dry_text.stdout.contains("? bytes"), "{}", dry_text.stdout);

    // take --dry-run must NOT claim "destroys nothing" and must report OVERWRITE.
    let take_dry = run(
        &temp.0,
        &["take", "main", "--root", "./work", "--dry-run", "--", "ln"],
    );
    assert_ok(&take_dry, "take dry-run");
    assert!(
        !take_dry.stdout.contains("destroys nothing"),
        "{}",
        take_dry.stdout
    );
    assert!(
        take_dry
            .stdout
            .contains("This take will DESTROY 1 file(s), 4096 bytes:"),
        "{}",
        take_dry.stdout
    );
    assert!(
        take_dry
            .stdout
            .contains("overwrite ln (4096 bytes lost, replaced by a link)"),
        "{}",
        take_dry.stdout
    );

    // Unconfirmed `take` must mark destructive: true in its ceremony JSON.
    let take_unconfirmed = run(
        &temp.0,
        &["take", "main", "--root", "./work", "--json", "--", "ln"],
    );
    assert_eq!(take_unconfirmed.code, 1, "{}", take_unconfirmed.stdout);
    let ceremony = json(&take_unconfirmed);
    assert_eq!(
        field(&ceremony, &["details", "consequence", "destructive"]).as_bool(),
        Some(true),
        "{}",
        take_unconfirmed.stdout
    );
    assert_eq!(
        field(
            &ceremony,
            &["details", "consequence", "announcement", "overwrite_count"]
        )
        .as_int(),
        Some(1),
        "{}",
        take_unconfirmed.stdout
    );

    // Same-target link in `take --dry-run` still destroys nothing.
    let take_same = run(
        &temp.0,
        &[
            "take",
            "main",
            "--root",
            "./work",
            "--dry-run",
            "--",
            "same",
        ],
    );
    assert_ok(&take_same, "take same-target link");
    assert!(
        take_same.stdout.contains("This take destroys nothing"),
        "{}",
        take_same.stdout
    );

    // Executing `take --yes` reports OVERWRITING 4096 bytes in text.
    let take_yes = run(
        &temp.0,
        &["take", "main", "--root", "./work", "--yes", "--", "ln"],
    );
    assert_ok(&take_yes, "take --yes");
    assert!(
        take_yes.stdout.contains("1 of them OVERWRITING 4096 bytes"),
        "{}",
        take_yes.stdout
    );
    assert_eq!(
        std::fs::read_link(work.join("ln")).unwrap().to_str(),
        Some("target_a")
    );

    // Now replace symlink `ln` with a DIFFERENT-target symlink `target_other` (12 bytes).
    std::fs::remove_file(work.join("ln")).unwrap();
    std::os::unix::fs::symlink("target_other", work.join("ln")).unwrap();

    let diff_link = run(&temp.0, &["load", "main", "--root", "./work", "--dry-run"]);
    assert_ok(&diff_link, "load dry-run different-target link");
    assert!(
        diff_link.stdout.contains("OVERWRITE 1 file(s), 12 bytes"),
        "{}",
        diff_link.stdout
    );
    assert!(
        diff_link
            .stdout
            .contains("overwrite ln (12 bytes lost, a link replaced by a link)"),
        "{}",
        diff_link.stdout
    );
    assert!(
        !diff_link.stdout.contains("replaced by a file") && !diff_link.stdout.contains("? bytes"),
        "{}",
        diff_link.stdout
    );

    let load_yes = run(&temp.0, &LOAD_YES);
    assert_ok(&load_yes, "load --yes different-target link");
    assert!(
        load_yes.stdout.contains("OVERWRITING 12 bytes"),
        "{}",
        load_yes.stdout
    );
    assert_eq!(
        std::fs::read_link(work.join("ln")).unwrap().to_str(),
        Some("target_a")
    );
}

// ---------------------------------------------------------------------------
// Item 2: FIFO or Unix socket at a link path is refused BEFORE rescue and
// BEFORE any delete.
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn fifo_and_socket_at_link_path_refused_before_rescue_and_deletes() {
    for kind in ["fifo", "socket"] {
        let temp = TempDir::new(&format!("swap-item2-{kind}"));
        let work = temp.0.join("work");
        std::fs::create_dir_all(&work).unwrap();
        write(&temp, "keep.txt", "saved keep\n");
        std::os::unix::fs::symlink("target_a", work.join("ln")).unwrap();
        init_and_save(&temp, "with-link");

        std::fs::remove_file(work.join("ln")).unwrap();
        let _listener = if kind == "fifo" {
            mkfifo(&work.join("ln"));
            None
        } else {
            Some(std::os::unix::net::UnixListener::bind(work.join("ln")).unwrap())
        };
        write(&temp, "stray.txt", "must not be deleted\n");
        write(&temp, "keep.txt", "edited keep\n");

        for args in [
            vec!["restore-files", "main", "--root", "./work", "--dry-run"],
            vec![
                "restore-files",
                "main",
                "--root",
                "./work",
                "--yes",
                "--confirm-unusual",
            ],
            vec!["load", "main", "--root", "./work", "--dry-run"],
            vec![
                "load",
                "main",
                "--root",
                "./work",
                "--yes",
                "--confirm-unusual",
            ],
            vec!["take", "main", "--root", "./work", "--dry-run", "--", "ln"],
            vec!["take", "main", "--root", "./work", "--yes", "--", "ln"],
        ] {
            let out = run(&temp.0, &args);
            assert_eq!(out.code, 1, "{kind} {args:?}: {}{}", out.stdout, out.stderr);
            assert_eq!(
                code_of(&out),
                "fs/type-mismatch",
                "{kind} {args:?}: {}",
                out.stderr
            );
            assert!(out.stderr.contains("ln"), "{kind} {args:?}: {}", out.stderr);
            assert!(
                out.stderr.contains("special file"),
                "{kind} {args:?}: {}",
                out.stderr
            );
            assert!(
                out.stderr.contains("nothing was changed"),
                "{kind} {args:?}: {}",
                out.stderr
            );
            // Nothing deleted, nothing overwritten, no rescue head, no intent.
            assert_eq!(
                std::fs::read_to_string(work.join("stray.txt")).unwrap(),
                "must not be deleted\n",
                "{kind} {args:?} deleted stray.txt"
            );
            assert_eq!(
                std::fs::read_to_string(work.join("keep.txt")).unwrap(),
                "edited keep\n",
                "{kind} {args:?} overwrote keep.txt"
            );
            assert!(
                !temp.0.join(RECORD).exists(),
                "{kind} {args:?} left an interrupted restore record"
            );
            let heads = run(&temp.0, &["heads", "--all"]);
            assert_ok(&heads, "heads");
            assert!(
                !heads.stdout.contains("pre-"),
                "{kind} {args:?} created a rescue head:\n{}",
                heads.stdout
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Item 3: `--continue` after a file→directory swap crash verifies on the
// first try (no spurious `restore/outcome-unverified`).
// ---------------------------------------------------------------------------

#[test]
fn continue_after_file_to_directory_swap_crash_verifies_on_first_try() {
    let temp = TempDir::new("swap-item3");
    write(&temp, "a/b", "saved b\n");
    write(&temp, "keep.txt", "saved keep\n");
    init_and_save(&temp, "dir-a");

    // Replace directory `a/b` with regular file `a`.
    std::fs::remove_dir_all(temp.0.join("work/a")).unwrap();
    write(&temp, "a", "file a\n");

    let crashed = run_crash(&temp.0, "restore:rescued-nothing-deleted", &LOAD_YES);
    assert_ne!(crashed.code, 0, "expected crash: {}", crashed.stderr);
    assert!(temp.0.join(RECORD).exists());
    assert_eq!(phase(&temp), "rescued");

    let continued = run(
        &temp.0,
        &["load", "--continue", "--yes", "--confirm-unusual"],
    );
    assert_ok(&continued, "first --continue after file->dir swap");
    assert_eq!(phase(&temp), "complete");
    let now = files(&temp);
    assert_eq!(now.get("a/b").map(String::as_str), Some("saved b\n"));
    assert_eq!(
        now.get("keep.txt").map(String::as_str),
        Some("saved keep\n")
    );
    assert!(!now.contains_key("a"));

    // Store is unblocked.
    let save = run(
        &temp.0,
        &[
            "save",
            "--root",
            "./work",
            "--store",
            ".checkpoints",
            "-m",
            "after",
        ],
    );
    assert_ok(&save, "save after continue");
}

// ---------------------------------------------------------------------------
// Item 4: `--abort` undoes a file→directory (and symlink→directory) restore
// once writes have started, while preserving the rescue-first rule.
// ---------------------------------------------------------------------------

fn crash_file_to_dir_mid_write(tag: &str, verb: &str) -> TempDir {
    let temp = TempDir::new(tag);
    write(&temp, "a/b", "checkpoint b\n");
    write(&temp, "a/sub/c", "checkpoint c\n");
    write(&temp, "z.txt", "checkpoint z\n");
    init_and_save(&temp, "dir-a");

    // Replace directory `a/` with regular file `a` and edit `z.txt`.
    std::fs::remove_dir_all(temp.0.join("work/a")).unwrap();
    write(&temp, "a", "original file a\n");
    write(&temp, "z.txt", "original z\n");

    let args: Vec<&str> = match verb {
        "load" => LOAD_YES.to_vec(),
        "restore-files" => vec![
            "restore-files",
            "main",
            "--root",
            "./work",
            "--yes",
            "--confirm-unusual",
        ],
        other => panic!("unexpected verb {other}"),
    };
    let crashed = run_crash(&temp.0, "restore:mid-write", &args);
    assert_ne!(crashed.code, 0, "expected crash: {}", crashed.stderr);
    assert!(temp.0.join(RECORD).exists());
    assert!(
        temp.0.join("work/a").is_dir() && temp.0.join("work/a/b").is_file(),
        "expected mid-write to have created a/b"
    );
    temp
}

#[test]
fn abort_undoes_file_to_directory_swap_after_writes_started() {
    for verb in ["load", "restore-files"] {
        let temp = crash_file_to_dir_mid_write(&format!("swap-item4-{verb}"), verb);
        // Simulate a user edit inside `a/` after the crash; `--abort` must rescue it first.
        write(&temp, "a/user-note.txt", "important post-crash note\n");

        // Dry run must succeed and plan to remove `a/b`, `a/user-note.txt`, and `a/`.
        let dry = run(&temp.0, &[verb, "--abort", "--dry-run"]);
        assert_ok(&dry, &format!("{verb} --abort --dry-run"));

        // Confirmed abort puts original file `a` and `z.txt` back.
        let aborted = run(&temp.0, &[verb, "--abort", "--yes", "--confirm-unusual"]);
        assert_ok(&aborted, &format!("{verb} --abort --yes"));
        assert_eq!(phase(&temp), "complete");
        assert!(temp.0.join("work/a").is_file());
        let now = files(&temp);
        assert_eq!(now.get("a").map(String::as_str), Some("original file a\n"));
        assert_eq!(now.get("z.txt").map(String::as_str), Some("original z\n"));
        assert_eq!(now.len(), 2, "{now:?}");

        // The user's post-crash note inside `a/` was rescued before deletion.
        let rescues = rescues_made_since(&temp, &[]);
        assert!(
            some_rescue_holds(&rescues, "a/user-note.txt", "important post-crash note\n"),
            "post-crash file inside a/ must be in a rescue: {rescues:?}"
        );
        assert!(
            some_rescue_holds(&rescues, "a/b", "checkpoint b\n"),
            "written file a/b must be in a rescue: {rescues:?}"
        );

        let save = run(
            &temp.0,
            &[
                "save",
                "--root",
                "./work",
                "--store",
                ".checkpoints",
                "-m",
                "after-abort",
            ],
        );
        assert_ok(&save, "save after abort");
    }
}

#[test]
fn abort_after_empty_dir_left_by_prior_abort_crash_succeeds() {
    let temp = crash_file_to_dir_mid_write("swap-item4-empty", "load");
    // Remove files inside `a/` to simulate a prior `--abort` that crashed
    // between `delete_pass` and removing the empty directory `a/`.
    std::fs::remove_file(temp.0.join("work/a/b")).unwrap();
    std::fs::create_dir_all(temp.0.join("work/a/empty-sub")).unwrap();

    let aborted = run(&temp.0, &["load", "--abort", "--yes", "--confirm-unusual"]);
    assert_ok(&aborted, "abort with empty blocking directory");
    assert_eq!(phase(&temp), "complete");
    assert_eq!(
        files(&temp).get("a").map(String::as_str),
        Some("original file a\n")
    );
}

#[cfg(unix)]
#[test]
fn abort_undoes_symlink_to_directory_swap_after_writes_started() {
    let temp = TempDir::new("swap-item4-symlink");
    write(&temp, "a/b", "checkpoint b\n");
    write(&temp, "z.txt", "checkpoint z\n");
    init_and_save(&temp, "dir-a");

    std::fs::remove_dir_all(temp.0.join("work/a")).unwrap();
    std::os::unix::fs::symlink("../orig-target", temp.0.join("work/a")).unwrap();

    let crashed = run_crash(&temp.0, "restore:mid-write", &LOAD_YES);
    assert_ne!(crashed.code, 0, "{}", crashed.stderr);
    assert!(temp.0.join("work/a/b").is_file());

    let aborted = run(&temp.0, &["load", "--abort", "--yes", "--confirm-unusual"]);
    assert_ok(&aborted, "abort symlink->dir swap");
    assert_eq!(phase(&temp), "complete");
    assert_eq!(
        std::fs::read_link(temp.0.join("work/a")).unwrap().to_str(),
        Some("../orig-target")
    );
}

#[test]
fn abort_refuses_blocking_dir_holding_unrescued_ignored_or_protected_entries() {
    // Case 1: ignored file inside `a/`.
    let temp = TempDir::new("swap-item4-ignored");
    write(&temp, ".ckptignore", "*.ignored\n");
    write(&temp, "a/b", "checkpoint b\n");
    write(&temp, "z.txt", "checkpoint z\n");
    init_and_save(&temp, "dir-a");

    std::fs::remove_dir_all(temp.0.join("work/a")).unwrap();
    write(&temp, "a", "original file a\n");
    let crashed = run_crash(&temp.0, "restore:mid-write", &LOAD_YES);
    assert_ne!(crashed.code, 0, "{}", crashed.stderr);
    write(&temp, "a/secret.ignored", "must never be deleted\n");

    for args in [
        vec!["load", "--abort", "--dry-run"],
        vec!["load", "--abort", "--yes", "--confirm-unusual"],
    ] {
        let out = run(&temp.0, &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(
            code_of(&out),
            "restore/directory-in-the-way",
            "{args:?}: {}",
            out.stderr
        );
        assert!(
            out.stderr.contains("nothing was changed"),
            "{args:?}: {}",
            out.stderr
        );
        assert_eq!(
            std::fs::read_to_string(temp.0.join("work/a/secret.ignored")).unwrap(),
            "must never be deleted\n"
        );
        assert_eq!(
            std::fs::read_to_string(temp.0.join("work/a/b")).unwrap(),
            "checkpoint b\n",
            "{args:?} must not delete a/b when a/ cannot be cleared"
        );
    }

    // Case 2: `.git` boundary inside `a/`.
    let temp = crash_file_to_dir_mid_write("swap-item4-git", "load");
    write(&temp, "a/.git/HEAD", "ref: refs/heads/main\n");
    let out = run(&temp.0, &["load", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/directory-in-the-way",
        "{}",
        out.stderr
    );
    assert!(temp.0.join("work/a/.git/HEAD").is_file());
    assert!(temp.0.join("work/a/b").is_file());

    // Case 3: FIFO inside `a/` (Unix).
    #[cfg(unix)]
    {
        let temp = crash_file_to_dir_mid_write("swap-item4-fifo", "load");
        mkfifo(&temp.0.join("work/a/pipe"));
        let out = run(&temp.0, &["load", "--abort", "--yes", "--confirm-unusual"]);
        assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
        assert_eq!(
            code_of(&out),
            "restore/directory-in-the-way",
            "{}",
            out.stderr
        );
        assert!(
            out.stderr
                .contains("holds entries this abort does not delete")
                && out.stderr.contains("nothing was changed"),
            "{}",
            out.stderr
        );
        assert!(temp.0.join("work/a/pipe").exists());
        assert!(temp.0.join("work/a/b").is_file());
    }
}

#[test]
fn abort_stops_before_deleting_if_late_file_appears_during_rescue() {
    let temp = crash_file_to_dir_mid_write("swap-item4-during-rescue", "load");
    let out = run_paused(
        &temp.0,
        "restore:rescued-before-intent",
        &["load", "--abort", "--yes", "--confirm-unusual"],
        || {
            write(&temp, "a/during-rescue.txt", "dropped during rescue\n");
        },
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/directory-in-the-way",
        "{}",
        out.stderr
    );
    // Nothing was deleted because the re-check runs before recording intent or deleting.
    assert_eq!(
        std::fs::read_to_string(temp.0.join("work/a/during-rescue.txt")).unwrap(),
        "dropped during rescue\n"
    );
    assert_eq!(
        std::fs::read_to_string(temp.0.join("work/a/b")).unwrap(),
        "checkpoint b\n"
    );
}

#[test]
fn abort_undoes_nested_file_to_directory_swap_keeping_parent_directory() {
    let temp = TempDir::new("swap-item4-nested");
    write(&temp, "sub/a/b", "checkpoint b\n");
    write(&temp, "sub/keep.txt", "checkpoint keep\n");
    write(&temp, "z.txt", "checkpoint z\n");
    init_and_save(&temp, "nested-dir");

    std::fs::remove_dir_all(temp.0.join("work/sub/a")).unwrap();
    write(&temp, "sub/a", "original nested file\n");
    write(&temp, "z.txt", "original z\n");

    let crashed = run_crash(&temp.0, "restore:mid-write", &LOAD_YES);
    assert_ne!(crashed.code, 0, "{}", crashed.stderr);
    assert!(temp.0.join("work/sub/a/b").is_file());

    let aborted = run(&temp.0, &["load", "--abort", "--yes", "--confirm-unusual"]);
    assert_ok(&aborted, "abort nested file->dir swap");
    assert_eq!(phase(&temp), "complete");
    let now = files(&temp);
    assert_eq!(
        now.get("sub/a").map(String::as_str),
        Some("original nested file\n")
    );
    assert_eq!(
        now.get("sub/keep.txt").map(String::as_str),
        Some("checkpoint keep\n")
    );
    assert_eq!(now.get("z.txt").map(String::as_str), Some("original z\n"));
}

#[cfg(windows)]
#[test]
fn windows_continue_after_case_folded_file_to_dir_and_case_only_rename_verifies() {
    let temp = TempDir::new("swap-item3-win");
    write(&temp, "Dir/b", "saved b\n");
    write(&temp, "readme", "saved readme\n");
    init_and_save(&temp, "win-case");

    std::fs::remove_dir_all(temp.0.join("work/Dir")).unwrap();
    write(&temp, "dir", "file dir\n");
    std::fs::remove_file(temp.0.join("work/readme")).unwrap();
    write(&temp, "README", "old readme\n");

    let crashed = run_crash(&temp.0, "restore:rescued-nothing-deleted", &LOAD_YES);
    assert_ne!(crashed.code, 0, "{}", crashed.stderr);

    let continued = run(
        &temp.0,
        &["load", "--continue", "--yes", "--confirm-unusual"],
    );
    assert_ok(&continued, "windows --continue after case swap");
    assert_eq!(phase(&temp), "complete");
    assert_eq!(
        std::fs::read_to_string(temp.0.join("work/Dir/b")).unwrap(),
        "saved b\n"
    );
    assert_eq!(
        std::fs::read_to_string(temp.0.join("work/readme")).unwrap(),
        "saved readme\n"
    );
}

#[test]
fn abort_never_deletes_late_file_created_in_blocking_dir_after_rescue() {
    let temp = crash_file_to_dir_mid_write("swap-item4-race", "load");
    let out = run_paused(
        &temp.0,
        "restore:resolved-before-unlink",
        &["load", "--abort", "--yes", "--confirm-unusual"],
        || {
            write(&temp, "a/late.txt", "created after rescue\n");
        },
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/directory-in-the-way",
        "{}",
        out.stderr
    );
    assert_eq!(
        std::fs::read_to_string(temp.0.join("work/a/late.txt")).unwrap(),
        "created after rescue\n"
    );
    // A follow-up `--abort` rescues `a/late.txt` and succeeds cleanly.
    let again = run(&temp.0, &["load", "--abort", "--yes", "--confirm-unusual"]);
    assert_ok(&again, "follow-up abort after late file");
    assert_eq!(
        files(&temp).get("a").map(String::as_str),
        Some("original file a\n")
    );
    let rescues = rescues_made_since(&temp, &[]);
    assert!(
        some_rescue_holds(&rescues, "a/late.txt", "created after rescue\n"),
        "follow-up abort must rescue late file before removing it: {rescues:?}"
    );
}

// ---------------------------------------------------------------------------
// Item 5: accurate `restore/changed-after-rescue` advice for special files
// and ignored files (never falsely claiming a new rescue will include them).
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn changed_after_rescue_advice_for_late_fifo_is_accurate_and_names_way_out() {
    let temp = TempDir::new("swap-item5-fifo");
    write(&temp, "a.txt", "saved a\n");
    init_and_save(&temp, "first");
    write(&temp, "extra.txt", "user extra\n");

    let out = run_paused(&temp.0, "restore:resolved-before-unlink", &LOAD_YES, || {
        std::fs::remove_file(temp.0.join("work/extra.txt")).unwrap();
        mkfifo(&temp.0.join("work/extra.txt"));
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/changed-after-rescue",
        "{}",
        out.stderr
    );
    assert!(
        !out.stderr
            .contains("Recovery takes a new rescue that includes this path"),
        "misleading advice for a special file:\n{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("special file") && out.stderr.contains("By hand, nothing is deleted:"),
        "expected accurate special-file advice + by-hand steps:\n{}",
        out.stderr
    );
}

#[cfg(target_os = "linux")]
#[test]
fn case_sensitive_linux_late_case_sibling_does_not_claim_case_mismatch_and_continue_succeeds() {
    let temp = TempDir::new("swap-item5-case-sibling");
    write(&temp, "README", "saved README\n");
    init_and_save(&temp, "with-readme");

    // Replace `README` with case-sibling `readme` on case-sensitive Linux.
    std::fs::remove_file(temp.0.join("work/README")).unwrap();
    write(&temp, "readme", "local readme\n");

    // Pause right before unlinking `readme`, then create `README` after rescue.
    let out = run_paused(
        &temp.0,
        "restore:resolved-before-unlink",
        &[
            "load",
            "main",
            "--root",
            "./work",
            "--yes",
            "--confirm-unusual",
            "--json",
        ],
        || {
            write(&temp, "README", "late README\n");
        },
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    assert_eq!(
        field(&doc, &["code"]).as_str(),
        Some("restore/changed-after-rescue"),
        "{}",
        out.stdout
    );
    assert_eq!(
        field(&doc, &["details", "reason"]).as_str(),
        Some("not-rescued"),
        "case-sensitive Linux must not claim a case mismatch: {}",
        out.stdout
    );
    let message = field(&doc, &["message"]).as_str().unwrap();
    assert!(
        !message.contains("differing only by case") && !message.contains("\"readme\""),
        "misleading case-mismatch advice on case-sensitive Linux:\n{message}"
    );
    assert!(
        message.contains("If README was created after the rescue"),
        "{message}"
    );
    assert_eq!(
        std::fs::read_to_string(temp.0.join("work/README")).unwrap(),
        "late README\n"
    );

    // `--continue` rescues the newly created `README` and succeeds immediately.
    let continued = run(
        &temp.0,
        &["load", "--continue", "--yes", "--confirm-unusual"],
    );
    assert_ok(&continued, "--continue after late case-sibling file");
    assert_eq!(phase(&temp), "complete");
    let now = files(&temp);
    assert_eq!(
        now.get("README").map(String::as_str),
        Some("saved README\n")
    );
    assert!(!now.contains_key("readme"));
    let rescues = rescues_made_since(&temp, &[]);
    assert!(
        some_rescue_holds(&rescues, "README", "late README\n"),
        "late README must be rescued before being overwritten: {rescues:?}"
    );
}
