use super::super::support::{json, run, run_crash, tree_bytes};
use super::field;
use super::{
    code_of, edit_all, edited, files, interrupted_load, interrupted_take, phase, project, record,
    rescue_contents, rescue_heads, saved, store_bytes, write, RECORD,
};

// ---------------------------------------------------------------------------
// R1, R2, R3: continue plans afresh, keeps what the person changed since
// ---------------------------------------------------------------------------

/// The core claim. After the stop the person edits a file the restore already
/// wrote, deletes one it had not reached, edits another and adds a new file.
/// `--continue` must not treat any of that as its own: the dry run lists it,
/// the run without `--yes` refuses, the delete of a file no checkpoint ever
/// held needs `--confirm-unusual`, and when it runs the new rescue head holds
/// every one of those changes. Only then does the tree match the checkpoint.
#[test]
fn continue_finishes_the_move_and_rescues_what_was_changed_since_the_stop() {
    let temp = interrupted_load("resolve-continue");
    write(&temp, "a.txt", "mine a\n");
    std::fs::remove_file(temp.0.join("work/b.txt")).unwrap();
    write(&temp, "c.txt", "mine c\n");
    write(&temp, "n.txt", "brand new\n");
    let before_tree = files(&temp);
    let before_store = store_bytes(&temp);
    let before_record = std::fs::read(temp.0.join(RECORD)).unwrap();

    // Looking changes nothing, and shows the person's changes as what they are.
    let dry = run(&temp.0, &["load", "--continue", "--dry-run"]);
    assert_eq!(dry.code, 0, "{}{}", dry.stdout, dry.stderr);
    assert!(dry.stdout.contains("n.txt"), "{}", dry.stdout);
    assert!(dry.stdout.contains("a.txt"), "{}", dry.stdout);
    assert!(dry.stdout.contains("this was a dry run"), "{}", dry.stdout);
    assert_eq!(files(&temp), before_tree);
    assert_eq!(store_bytes(&temp), before_store);

    // No consent, no change; and consent is the same ceremony as a new load.
    let bare = run(&temp.0, &["load", "--continue"]);
    assert_eq!(bare.code, 1, "{}", bare.stderr);
    assert_eq!(code_of(&bare), "ceremony/confirmation-required");
    let no_unusual = run(&temp.0, &["load", "--continue", "--yes"]);
    assert_eq!(no_unusual.code, 1, "{}", no_unusual.stderr);
    assert_eq!(code_of(&no_unusual), "restore/unusual-delete-set");
    assert_eq!(files(&temp), before_tree);
    assert_eq!(store_bytes(&temp), before_store);
    assert_eq!(std::fs::read(temp.0.join(RECORD)).unwrap(), before_record);

    let heads_before = rescue_heads(&temp);
    let done = run(
        &temp.0,
        &["load", "--continue", "--yes", "--confirm-unusual"],
    );
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    assert_eq!(files(&temp), saved());

    // The record is released only now, and remembers both rescues.
    assert_eq!(phase(&temp), "complete");
    assert_eq!(
        field(&record(&temp), &["lineage", "attempt"]).as_int(),
        Some(2)
    );
    assert_eq!(
        field(&record(&temp), &["lineage", "later_rescues"])
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // The new rescue head holds the tree exactly as it was when --continue
    // began, the person's changes included.
    let heads_after = rescue_heads(&temp);
    let new: Vec<_> = heads_after
        .iter()
        .filter(|h| !heads_before.contains(h))
        .collect();
    assert_eq!(new.len(), 1, "{heads_after:?}");
    let held = rescue_contents(&temp, new[0]);
    assert_eq!(held["a.txt"], "mine a\n");
    assert_eq!(held["c.txt"], "mine c\n");
    assert_eq!(held["n.txt"], "brand new\n");
    assert!(!held.contains_key("b.txt"), "{held:?}");

    assert_eq!(run(&temp.0, &["load", "--continue", "--dry-run"]).code, 1);
    let after = run(
        &temp.0,
        &["save", "--root", "./work", "--store", ".checkpoints"],
    );
    assert_eq!(after.code, 0, "{}{}", after.stdout, after.stderr);
}

/// `--abort` goes back to the tree as it was BEFORE the restore began (not to
/// the checkpoint, not to the half-way state), after saving everything that
/// is there now.
#[test]
fn abort_puts_the_tree_back_as_it_was_before_the_restore_and_rescues_later_edits() {
    let temp = interrupted_load("resolve-abort");
    write(&temp, "a.txt", "mine a\n");
    write(&temp, "n.txt", "brand new\n");
    std::fs::remove_file(temp.0.join("work/dir/d.txt")).unwrap();
    let before_tree = files(&temp);
    let before_store = store_bytes(&temp);

    let dry = run(&temp.0, &["load", "--abort", "--dry-run"]);
    assert_eq!(dry.code, 0, "{}{}", dry.stdout, dry.stderr);
    assert_eq!(files(&temp), before_tree);
    assert_eq!(store_bytes(&temp), before_store);
    let bare = run(&temp.0, &["load", "--abort"]);
    assert_eq!(bare.code, 1, "{}", bare.stderr);
    assert_eq!(files(&temp), before_tree);

    let heads_before = rescue_heads(&temp);
    let done = run(&temp.0, &["load", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    // Exactly the tree before the load began: all four edited files, no n.txt.
    assert_eq!(files(&temp), edited());

    let new: Vec<_> = rescue_heads(&temp)
        .into_iter()
        .filter(|h| !heads_before.contains(h))
        .collect();
    assert_eq!(new.len(), 1);
    let held = rescue_contents(&temp, &new[0]);
    assert_eq!(held["a.txt"], "mine a\n");
    assert_eq!(held["n.txt"], "brand new\n");
    assert!(!held.contains_key("dir/d.txt"));

    // The pointer never moved (a load moves it after the files), the record is
    // released, save is allowed again.
    assert_eq!(phase(&temp), "complete");
    let heads = run(&temp.0, &["heads"]);
    assert!(heads.stdout.contains("* main"), "{}", heads.stdout);
    let save = run(
        &temp.0,
        &["save", "--root", "./work", "--store", ".checkpoints"],
    );
    assert_eq!(save.code, 0, "{}{}", save.stdout, save.stderr);
}

// ---------------------------------------------------------------------------
// R4: idempotent, convergent
// ---------------------------------------------------------------------------

/// A `--continue` that is itself killed leaves a record a second `--continue`
/// finishes; and `--abort` after that failed `--continue` still goes back to
/// the tree before the ORIGINAL restore, not to the state the failed attempt
/// left.
#[test]
fn a_resolution_that_fails_leaves_a_record_the_next_one_picks_up() {
    let temp = interrupted_load("resolve-converge");
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let killed = run_crash(&temp.0, "restore:mid-write", &args);
    assert_ne!(killed.code, 0, "{}", killed.stderr);
    assert_ne!(phase(&temp), "complete");
    assert_eq!(
        field(&record(&temp), &["lineage", "attempt"]).as_int(),
        Some(2)
    );
    let refused = run(
        &temp.0,
        &["save", "--root", "./work", "--store", ".checkpoints"],
    );
    assert_eq!(code_of(&refused), "save/interrupted-restore-present");

    // Abort now: the original pre-restore tree, though the killed continue had
    // already switched more files.
    let aborted = run(&temp.0, &["load", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(aborted.code, 0, "{}{}", aborted.stdout, aborted.stderr);
    assert_eq!(files(&temp), edited());
    assert_eq!(phase(&temp), "complete");
    assert_eq!(
        field(&record(&temp), &["lineage", "attempt"]).as_int(),
        Some(3)
    );
    assert_eq!(
        field(&record(&temp), &["lineage", "later_rescues"])
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn a_killed_abort_is_finished_by_continue_or_by_abort_again() {
    for finish in ["--continue", "--abort"] {
        let temp = interrupted_load("resolve-abort-killed");
        let killed = run_crash(
            &temp.0,
            "restore:mid-write",
            &["load", "--abort", "--yes", "--confirm-unusual"],
        );
        assert_ne!(killed.code, 0, "{}", killed.stderr);
        assert_ne!(phase(&temp), "complete");
        let done = run(&temp.0, &["load", finish, "--yes", "--confirm-unusual"]);
        assert_eq!(done.code, 0, "{finish}: {}{}", done.stdout, done.stderr);
        let expect = if finish == "--continue" {
            saved()
        } else {
            edited()
        };
        assert_eq!(files(&temp), expect, "{finish}");
        assert_eq!(phase(&temp), "complete");
    }
}

/// `--abort` of a scoped take touches only the scope: `b.txt`, which the
/// person edited and is outside it, is left alone (a whole-tree abort would
/// have replaced it). Inside the scope the overwritten file goes back; the file
/// the take created is not deleted (a take never deletes) and is named.
#[test]
fn abort_of_a_take_restores_only_that_scope_and_names_what_it_leaves() {
    let temp = interrupted_take("resolve-take-abort");
    write(&temp, "b.txt", "mine b\n");
    write(&temp, "dir/z.txt", "mine z\n");

    let done = run(&temp.0, &["take", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    let now = files(&temp);
    assert_eq!(now["b.txt"], "mine b\n", "outside the scope: {now:?}");
    assert_eq!(now["dir/z.txt"], "edited dir/z.txt\n", "{now:?}");
    assert_eq!(now["dir/a.txt"], "saved dir/a.txt\n", "{now:?}");
    assert!(
        done.stdout.contains("dir/a.txt") && done.stdout.contains("left alone"),
        "{}",
        done.stdout
    );
    assert_eq!(phase(&temp), "complete");
    // What was overwritten is in the new rescue head.
    let heads = rescue_heads(&temp);
    let newest = heads
        .iter()
        .find(|h| h.ends_with("-2") || h.contains("abort"));
    let newest = newest.unwrap_or_else(|| panic!("{heads:?}"));
    assert_eq!(rescue_contents(&temp, newest)["dir/z.txt"], "mine z\n");
}

#[test]
fn continue_of_a_take_finishes_the_same_paths_and_nothing_else() {
    let temp = interrupted_take("resolve-take-continue");
    write(&temp, "b.txt", "mine b\n");
    let done = run(
        &temp.0,
        &["take", "--continue", "--yes", "--confirm-unusual"],
    );
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    let now = files(&temp);
    assert_eq!(now["dir/z.txt"], "saved dir/z.txt\n");
    assert_eq!(now["b.txt"], "mine b\n");
    assert_eq!(phase(&temp), "complete");
}

// ---------------------------------------------------------------------------
// restore-files, and the directory that held nothing
// ---------------------------------------------------------------------------

#[test]
fn restore_files_continue_and_abort() {
    for resolution in ["--continue", "--abort"] {
        let temp = project("resolve-restore-files");
        edit_all(&temp);
        let killed = run_crash(
            &temp.0,
            "restore:mid-write",
            &[
                "restore-files",
                "main",
                "--root",
                "./work",
                "--yes",
                "--confirm-unusual",
            ],
        );
        assert_ne!(killed.code, 0);
        let out = run(
            &temp.0,
            &["restore-files", resolution, "--yes", "--confirm-unusual"],
        );
        assert_eq!(out.code, 0, "{resolution}: {}{}", out.stdout, out.stderr);
        let expect = if resolution == "--continue" {
            saved()
        } else {
            edited()
        };
        assert_eq!(files(&temp), expect, "{resolution}");
    }
}

/// A restore into a directory that held nothing has no rescue copy. Going back
/// removes what the restore wrote (and, like any delete of a file no
/// checkpoint holds, rescues and asks about anything the person added since).
#[test]
fn abort_into_a_directory_that_held_nothing_removes_what_was_written() {
    let temp = project("resolve-empty");
    std::fs::create_dir_all(temp.0.join("empty")).unwrap();
    let killed = run_crash(
        &temp.0,
        "restore:mid-write",
        &[
            "restore-files",
            "main",
            "--root",
            "./empty",
            "--accept-different-root",
            "--yes",
        ],
    );
    assert_ne!(killed.code, 0, "{}", killed.stderr);
    assert_eq!(
        field(&record(&temp), &["rescue_ref"]).as_str(),
        Some("nothing-to-rescue")
    );
    assert!(temp.0.join("empty/a.txt").exists());
    std::fs::write(temp.0.join("empty/mine.txt"), b"added later\n").unwrap();

    let done = run(
        &temp.0,
        &[
            "restore-files",
            "--abort",
            "--accept-different-root",
            "--yes",
            "--confirm-unusual",
        ],
    );
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    assert!(tree_bytes(&temp.0.join("empty")).is_empty());
    assert_eq!(phase(&temp), "complete");
    // What was deleted is kept.
    let heads = rescue_heads(&temp);
    assert!(!heads.is_empty(), "{heads:?}");
    let held = rescue_contents(&temp, heads.last().unwrap());
    assert_eq!(held["mine.txt"], "added later\n");
}

// ---------------------------------------------------------------------------
// output
// ---------------------------------------------------------------------------

#[test]
fn the_machine_output_says_which_resolution_ran() {
    let temp = interrupted_load("resolve-json");
    let dry = run(&temp.0, &["load", "--continue", "--dry-run", "--json"]);
    assert_eq!(dry.code, 0, "{}{}", dry.stdout, dry.stderr);
    assert_eq!(
        field(&json(&dry), &["resolution"]).as_str(),
        Some("continue")
    );
    let done = run(
        &temp.0,
        &[
            "restore-files",
            "--abort",
            "--yes",
            "--confirm-unusual",
            "--json",
        ],
    );
    // A load record resolved by restore-files is refused (wrong verb).
    assert_eq!(done.code, 1);
    let ok = run(
        &temp.0,
        &["load", "--abort", "--yes", "--confirm-unusual", "--json"],
    );
    assert_eq!(ok.code, 0, "{}{}", ok.stdout, ok.stderr);
    assert_eq!(field(&json(&ok), &["resolution"]).as_str(), Some("abort"));
}
