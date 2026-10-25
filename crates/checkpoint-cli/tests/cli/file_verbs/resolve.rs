//! `ckpt load|take|restore-files --continue` and `--abort` (docs/HAZARDS.md
//! R1 to R12). Real binary, both OSes. Every interruption is made the way a
//! real one happens: the process is killed at a seam inside the write pass
//! (`restore:mid-write`), so the record on disk is the one a crash leaves.
//! File names are two or more characters on purpose.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use checkpoint_format::JsonValue;

use super::support::{json, run, run_bounded, run_crash, run_paused, tree_bytes, Outcome, TempDir};

pub(super) const LOAD_YES: [&str; 6] = [
    "load",
    "main",
    "--root",
    "./work",
    "--yes",
    "--confirm-unusual",
];
const RECORD: &str = ".checkpoints/restore/restore-intent.json";

pub(super) fn write(temp: &TempDir, rel: &str, text: &str) {
    let path = temp.0.join("work").join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A saved project: `a.txt`, `b.txt`, `c.txt` and `dir/d.txt`, each "saved <name>".
pub(super) fn project(tag: &str) -> TempDir {
    let temp = TempDir::new(tag);
    for name in ["a.txt", "b.txt", "c.txt", "dir/d.txt"] {
        write(&temp, name, &format!("saved {name}\n"));
    }
    assert_eq!(run(&temp.0, &["init", "--project", "resolve"]).code, 0);
    let save = run(
        &temp.0,
        &[
            "save",
            "--root",
            "./work",
            "--store",
            ".checkpoints",
            "-m",
            "first",
        ],
    );
    assert_eq!(save.code, 0, "{}", save.stderr);
    temp
}

pub(super) fn edit_all(temp: &TempDir) {
    for name in ["a.txt", "b.txt", "c.txt", "dir/d.txt"] {
        write(temp, name, &format!("edited {name}\n"));
    }
}

/// The working tree as `path -> text`.
pub(super) fn files(temp: &TempDir) -> BTreeMap<String, String> {
    tree_bytes(&temp.0.join("work"))
        .into_iter()
        .map(|(path, bytes)| {
            (
                path.to_string_lossy().replace('\\', "/"),
                String::from_utf8(bytes).unwrap(),
            )
        })
        .collect()
}

pub(super) fn saved() -> BTreeMap<String, String> {
    ["a.txt", "b.txt", "c.txt", "dir/d.txt"]
        .iter()
        .map(|n| (n.to_string(), format!("saved {n}\n")))
        .collect()
}

pub(super) fn edited() -> BTreeMap<String, String> {
    ["a.txt", "b.txt", "c.txt", "dir/d.txt"]
        .iter()
        .map(|n| (n.to_string(), format!("edited {n}\n")))
        .collect()
}

/// A project whose `load` was killed after it wrote its first file: `a.txt` is
/// the checkpoint's, the rest are still the edited ones, and the record says
/// "writing". The tree before the load was [`edited`].
fn interrupted_load(tag: &str) -> TempDir {
    let temp = project(tag);
    edit_all(&temp);
    let crashed = run_crash(&temp.0, "restore:mid-write", &LOAD_YES);
    assert_ne!(crashed.code, 0, "{}", crashed.stderr);
    assert!(temp.0.join(RECORD).exists());
    let now = files(&temp);
    assert_eq!(now["a.txt"], "saved a.txt\n", "{now:?}");
    assert_eq!(now["b.txt"], "edited b.txt\n", "{now:?}");
    temp
}

fn record(temp: &TempDir) -> JsonValue {
    let text = std::fs::read_to_string(temp.0.join(RECORD)).unwrap();
    checkpoint_format::parse_json(&text).unwrap()
}

fn field<'a>(value: &'a JsonValue, path: &[&str]) -> &'a JsonValue {
    let mut at = value;
    for key in path {
        at = at.as_object().unwrap().get(key).unwrap();
    }
    at
}

pub(super) fn phase(temp: &TempDir) -> String {
    field(&record(temp), &["phase"])
        .as_str()
        .unwrap()
        .to_string()
}

fn lineage_str(temp: &TempDir, key: &str) -> String {
    field(&record(temp), &["lineage", key])
        .as_str()
        .unwrap()
        .to_string()
}

pub(super) fn rescue_heads(temp: &TempDir) -> Vec<String> {
    let out = run(&temp.0, &["heads", "--all"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    out.stdout
        .lines()
        .filter_map(|line| {
            line.trim_start_matches(['*', ' '])
                .split_whitespace()
                .next()
        })
        .filter(|name| name.starts_with("pre-"))
        .map(str::to_string)
        .collect()
}

/// What a rescue head holds, read back by restoring it into a fresh directory.
pub(super) fn rescue_contents(temp: &TempDir, head: &str) -> BTreeMap<String, String> {
    let into = temp.0.join(format!("rescue-of-{head}"));
    std::fs::create_dir_all(&into).unwrap();
    let out = run(
        &temp.0,
        &[
            "restore-files",
            head,
            "--root",
            &format!("./rescue-of-{head}"),
            "--accept-different-root",
            "--yes",
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    tree_bytes(&into)
        .into_iter()
        .map(|(path, bytes)| {
            (
                path.to_string_lossy().replace('\\', "/"),
                String::from_utf8(bytes).unwrap(),
            )
        })
        .collect()
}

pub(super) fn code_of(out: &Outcome) -> String {
    let start = out.stderr.find('[').map(|i| i + 1).unwrap_or(0);
    let end = out.stderr[start..]
        .find(']')
        .map(|i| i + start)
        .unwrap_or(start);
    out.stderr[start..end].to_string()
}

fn record_file_of(temp: &TempDir, id: &str) -> PathBuf {
    let dir = temp.0.join(".checkpoints/records").join(&id[..2]);
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().unwrap().to_string_lossy().starts_with(id) {
            return path;
        }
    }
    panic!("no record file for {id}");
}

fn store_bytes(temp: &TempDir) -> Vec<(PathBuf, Vec<u8>)> {
    tree_bytes(&temp.0.join(".checkpoints"))
}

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

// ---------------------------------------------------------------------------
// R5: scoped records
// ---------------------------------------------------------------------------

/// Saved: `dir/a.txt`, `dir/z.txt`, `b.txt`. Before the take the person
/// deleted `dir/a.txt` (so the take CREATES it) and edited the other two. The
/// take is killed after writing `dir/a.txt`. After the stop the person edits
/// `b.txt` (outside the scope) and `dir/z.txt` (inside it).
fn interrupted_take(tag: &str) -> TempDir {
    let temp = TempDir::new(tag);
    for name in ["dir/a.txt", "dir/z.txt", "b.txt"] {
        write(&temp, name, &format!("saved {name}\n"));
    }
    assert_eq!(run(&temp.0, &["init", "--project", "resolve"]).code, 0);
    let save = run(
        &temp.0,
        &["save", "--root", "./work", "--store", ".checkpoints"],
    );
    assert_eq!(save.code, 0, "{}", save.stderr);
    std::fs::remove_file(temp.0.join("work/dir/a.txt")).unwrap();
    write(&temp, "dir/z.txt", "edited dir/z.txt\n");
    write(&temp, "b.txt", "edited b.txt\n");
    let killed = run_crash(
        &temp.0,
        "restore:mid-write",
        &[
            "take",
            "main",
            "--root",
            "./work",
            "--yes",
            "--confirm-unusual",
            "--",
            "dir/a.txt",
            "dir/z.txt",
        ],
    );
    assert_ne!(killed.code, 0, "{}", killed.stderr);
    assert_eq!(files(&temp)["dir/a.txt"], "saved dir/a.txt\n");
    assert_eq!(files(&temp)["dir/z.txt"], "edited dir/z.txt\n");
    temp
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
// R6: refuse with exact instructions, never guess
// ---------------------------------------------------------------------------

fn assert_nothing_changed(temp: &TempDir, tree: &BTreeMap<String, String>, record_bytes: &[u8]) {
    assert_eq!(&files(temp), tree);
    assert_eq!(std::fs::read(temp.0.join(RECORD)).unwrap(), record_bytes);
}

#[test]
fn a_missing_or_damaged_rescue_refuses_abort_and_changes_nothing() {
    let temp = interrupted_load("resolve-rescue-missing");
    let tree = files(&temp);
    let bytes = std::fs::read(temp.0.join(RECORD)).unwrap();
    let id = lineage_str(&temp, "rescue_id");
    let rescue_file = record_file_of(&temp, &id);
    let original = std::fs::read(&rescue_file).unwrap();

    // damaged
    std::fs::write(&rescue_file, b"not a record").unwrap();
    for args in [
        vec!["load", "--abort", "--dry-run"],
        vec!["load", "--abort", "--yes", "--confirm-unusual"],
    ] {
        let out = run(&temp.0, &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(code_of(&out), "restore/rescue-damaged", "{}", out.stderr);
        assert!(out.stderr.contains("--continue"), "{}", out.stderr);
        assert_nothing_changed(&temp, &tree, &bytes);
    }
    // missing
    std::fs::remove_file(&rescue_file).unwrap();
    let out = run(&temp.0, &["load", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(code_of(&out), "restore/rescue-missing", "{}", out.stderr);
    assert!(
        out.stderr.contains("restore-intent.json"),
        "names the file to move aside: {}",
        out.stderr
    );
    assert_nothing_changed(&temp, &tree, &bytes);
    // Nothing else was substituted: restore it and abort works.
    std::fs::write(&rescue_file, original).unwrap();
    let ok = run(&temp.0, &["load", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(ok.code, 0, "{}{}", ok.stdout, ok.stderr);
    assert_eq!(files(&temp), edited());
}

#[test]
fn a_missing_target_refuses_continue_and_points_at_abort() {
    let temp = interrupted_load("resolve-target-missing");
    let tree = files(&temp);
    let bytes = std::fs::read(temp.0.join(RECORD)).unwrap();
    let id = lineage_str(&temp, "target_id");
    let file = record_file_of(&temp, &id);
    let original = std::fs::read(&file).unwrap();
    std::fs::remove_file(&file).unwrap();
    let out = run(
        &temp.0,
        &["load", "--continue", "--yes", "--confirm-unusual"],
    );
    assert_eq!(code_of(&out), "restore/target-missing", "{}", out.stderr);
    assert!(out.stderr.contains("ckpt load --abort"), "{}", out.stderr);
    assert_nothing_changed(&temp, &tree, &bytes);
    std::fs::write(&file, original).unwrap();
}

/// `load` ends by moving the head's pointer. If the head names another
/// checkpoint now, `--continue` will not put one checkpoint's files under
/// another's pointer.
#[test]
fn continue_of_a_load_refuses_when_the_head_has_moved() {
    let temp = interrupted_load("resolve-target-moved");
    let tree = files(&temp);
    let bytes = std::fs::read(temp.0.join(RECORD)).unwrap();
    let head = temp.0.join(".checkpoints/heads/main.json");
    let text = std::fs::read_to_string(&head).unwrap();
    let id = lineage_str(&temp, "target_id");
    // Point `main` at the rescue checkpoint instead.
    let rescue = lineage_str(&temp, "rescue_id");
    std::fs::write(&head, text.replace(&id, &rescue)).unwrap();
    let out = run(
        &temp.0,
        &["load", "--continue", "--yes", "--confirm-unusual"],
    );
    assert_eq!(code_of(&out), "restore/target-moved", "{}", out.stderr);
    assert!(out.stderr.contains("ckpt load --abort"), "{}", out.stderr);
    assert_nothing_changed(&temp, &tree, &bytes);
}

#[test]
fn a_record_without_a_lineage_is_refused_with_the_steps_by_hand() {
    let temp = interrupted_load("resolve-legacy");
    let text = std::fs::read_to_string(temp.0.join(RECORD)).unwrap();
    let cut = text.find(",\n  \"lineage\"").unwrap();
    std::fs::write(temp.0.join(RECORD), format!("{}\n}}\n", &text[..cut])).unwrap();
    let tree = files(&temp);
    let bytes = std::fs::read(temp.0.join(RECORD)).unwrap();
    for flag in ["--continue", "--abort"] {
        let out = run(&temp.0, &["load", flag, "--yes"]);
        assert_eq!(
            code_of(&out),
            "restore/record-cannot-be-resolved",
            "{}",
            out.stderr
        );
        assert!(out.stderr.contains("by hand"), "{}", out.stderr);
        assert!(
            out.stderr.contains("(3) move")
                && out.stderr.contains("Do not run `ckpt save` before step 3"),
            "{}",
            out.stderr
        );
        assert!(out.stderr.contains("restore-intent.json"), "{}", out.stderr);
        assert_nothing_changed(&temp, &tree, &bytes);
    }
    // And the hand steps still work.
    std::fs::rename(temp.0.join(RECORD), temp.0.join(format!("{RECORD}.kept"))).unwrap();
    assert_eq!(run(&temp.0, &LOAD_YES).code, 0);
}

#[test]
fn the_wrong_verb_none_to_resolve_and_bad_arguments_are_refused() {
    let temp = interrupted_load("resolve-refusals");
    let tree = files(&temp);
    let bytes = std::fs::read(temp.0.join(RECORD)).unwrap();
    for (args, code, exit) in [
        (
            vec!["take", "--continue"],
            "restore/wrong-verb-for-record",
            1,
        ),
        (
            vec!["restore-files", "--abort"],
            "restore/wrong-verb-for-record",
            1,
        ),
        (vec!["load", "--continue", "--abort"], "cli/usage", 2),
        (vec!["load", "main", "--continue"], "cli/usage", 2),
        (vec!["load", "--abort", "--root", "./work"], "cli/usage", 2),
        (vec!["take", "--continue", "--", "a.txt"], "cli/usage", 2),
    ] {
        let out = run(&temp.0, &args);
        assert_eq!(out.code, exit, "{args:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(code_of(&out), code, "{args:?}: {}", out.stderr);
        assert_nothing_changed(&temp, &tree, &bytes);
    }
    assert!(run(&temp.0, &["take", "--continue"])
        .stderr
        .contains("ckpt load --continue"));

    // Nothing interrupted, and a finished restore, are both "nothing to resolve".
    let done = run(&temp.0, &["load", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    for flag in ["--continue", "--abort"] {
        let out = run(&temp.0, &["load", flag, "--yes"]);
        assert_eq!(
            code_of(&out),
            "restore/nothing-to-resolve",
            "{}",
            out.stderr
        );
    }
    let fresh = project("resolve-none");
    let out = run(&fresh.0, &["load", "--continue", "--dry-run"]);
    assert_eq!(
        code_of(&out),
        "restore/nothing-to-resolve",
        "{}",
        out.stderr
    );
}

#[test]
fn an_unreadable_record_is_not_resolved_and_not_touched() {
    let temp = interrupted_load("resolve-unreadable");
    std::fs::write(temp.0.join(RECORD), b"{\"phase\":").unwrap();
    for flag in ["--continue", "--abort"] {
        let out = run(&temp.0, &["load", flag, "--yes", "--confirm-unusual"]);
        assert_eq!(code_of(&out), "restore/intent-unreadable", "{}", out.stderr);
    }
    assert_eq!(std::fs::read(temp.0.join(RECORD)).unwrap(), b"{\"phase\":");
}

/// The record names the directory by its identity. A directory of the same
/// name created since (the old one moved away) is not that directory.
#[test]
fn a_replaced_root_is_refused() {
    let temp = interrupted_load("resolve-root-changed");
    let bytes = std::fs::read(temp.0.join(RECORD)).unwrap();
    std::fs::rename(temp.0.join("work"), temp.0.join("work-old")).unwrap();
    std::fs::create_dir_all(temp.0.join("work")).unwrap();
    for flag in ["--continue", "--abort"] {
        let out = run(&temp.0, &["load", flag, "--yes", "--confirm-unusual"]);
        assert_eq!(
            code_of(&out),
            "restore/root-changed",
            "{flag}: {}",
            out.stderr
        );
    }
    assert_eq!(std::fs::read(temp.0.join(RECORD)).unwrap(), bytes);
    assert!(tree_bytes(&temp.0.join("work")).is_empty());
}

// ---------------------------------------------------------------------------
// R7: the other verbs
// ---------------------------------------------------------------------------

/// While the record is on disk, every verb that saves a tree or moves a head
/// refuses and changes nothing.
#[test]
fn verbs_that_save_a_tree_or_move_a_head_refuse_while_a_restore_is_interrupted() {
    let temp = interrupted_load("resolve-guarded");
    let before = store_bytes(&temp);
    let tree = files(&temp);
    for (args, code) in [
        (
            vec!["save", "--root", "./work", "--store", ".checkpoints"],
            "save/interrupted-restore-present",
        ),
        (
            vec!["fork", "main", "side", "--yes"],
            "head/interrupted-restore-present",
        ),
        (
            vec!["fork", "main", "--load", "--yes"],
            "head/interrupted-restore-present",
        ),
        (
            vec!["overwrite", "main", "pre-load-0000", "--yes"],
            "head/interrupted-restore-present",
        ),
        (
            vec!["delete", "main", "--force"],
            "head/interrupted-restore-present",
        ),
        (vec!["undo"], "head/interrupted-restore-present"),
        (vec!["redo"], "head/interrupted-restore-present"),
    ] {
        let out = run(&temp.0, &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(code_of(&out), code, "{args:?}: {}", out.stderr);
        assert!(
            out.stderr.contains("--continue"),
            "{args:?}: {}",
            out.stderr
        );
        assert_eq!(store_bytes(&temp), before, "{args:?}");
        assert_eq!(files(&temp), tree, "{args:?}");
    }
}

/// R8, mutation N24 of PR #4 review 2. The record is read AFTER the shared
/// guard is taken, never before: a restore that began and was interrupted
/// between a read and a later guard would be missed, and the save would
/// record the half-restored tree. Paused with the guard held and the record
/// not yet read, a restore started now must be refused as running (a read made
/// before the guard would leave the guard free and the restore would run).
#[test]
fn a_restore_cannot_begin_between_the_guard_and_the_record_read_of_a_save() {
    let temp = project("r8-order");
    edit_all(&temp);
    let before = files(&temp);
    let mut restore = None;
    let out = run_paused(
        &temp.0,
        "restore:guard-held-before-record-read",
        &["save", "--root", "./work", "--store", ".checkpoints"],
        || {
            restore = Some(run(
                &temp.0,
                &[
                    "restore-files",
                    "main",
                    "--root",
                    "./work",
                    "--yes",
                    "--confirm-unusual",
                ],
            ));
        },
    );
    let restore = restore.expect("the seam engaged");
    assert_eq!(restore.code, 1, "{}{}", restore.stdout, restore.stderr);
    assert_eq!(code_of(&restore), "restore/another-restore-running");
    assert_eq!(
        files(&temp),
        before,
        "the restore must not have touched the tree"
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

// ---------------------------------------------------------------------------
// R8: concurrency
// ---------------------------------------------------------------------------

/// A restore that is running holds the guard. Another restore, a `--continue`
/// and `save` are refused as "running", not mistaken for an interrupted one,
/// and nothing they would have done is done.
#[test]
fn a_restore_that_is_running_is_not_an_interrupted_one() {
    let temp = interrupted_load("resolve-running");
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let tree = files(&temp);
    let mut seen = Vec::new();
    let out = run_paused(&temp.0, "restore:rescued-before-intent", &args, || {
        for second in [
            vec!["load", "--continue", "--yes", "--confirm-unusual"],
            vec!["load", "--abort", "--yes", "--confirm-unusual"],
            vec!["load", "--abort", "--dry-run"],
            vec!["restore-files", "main", "--yes", "--confirm-unusual"],
            vec!["save", "--root", "./work", "--store", ".checkpoints"],
        ] {
            let other = run(&temp.0, &second);
            seen.push((second.join(" "), other.code, code_of(&other)));
        }
        assert_eq!(files(&temp), tree);
    });
    // Only the paused run holds the guard before it takes the lock in the
    // executor; the second callers saw it held (or, for the unlocked first
    // look, refused because the record blocks): none of them did anything.
    for (cmd, code, refusal) in &seen {
        assert_eq!(*code, 1, "{cmd}: {refusal}");
    }
    assert!(
        seen.iter()
            .filter(|(_, _, c)| c == "restore/another-restore-running")
            .count()
            >= 3,
        "{seen:?}"
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(files(&temp), saved());
}

/// `--continue` read the record, showed it, and the record changed before the
/// run began (another ckpt process finished or replaced it): refuse.
#[test]
fn a_record_that_changed_after_it_was_read_is_refused() {
    let temp = interrupted_load("resolve-record-changed");
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let tree = files(&temp);
    let out = run_paused(&temp.0, "load:planned-before-confirm", &args, || {
        let text = std::fs::read_to_string(temp.0.join(RECORD)).unwrap();
        std::fs::write(
            temp.0.join(RECORD),
            text.replace("\"attempt\": 1", "\"attempt\": 7"),
        )
        .unwrap();
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(code_of(&out), "restore/record-changed", "{}", out.stderr);
    assert_eq!(files(&temp), tree);
    assert_ne!(phase(&temp), "complete");
}

// ---------------------------------------------------------------------------
// R9: released only when the tree has been looked at again
// ---------------------------------------------------------------------------

#[test]
fn the_record_is_kept_when_the_tree_no_longer_matches_after_the_writes() {
    let temp = interrupted_load("resolve-unverified");
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "restore:written-before-verify", &args, || {
        // A program re-writes a file the restore had written.
        write(&temp, "c.txt", "someone else wrote this\n");
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/outcome-unverified",
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("c.txt"), "{}", out.stderr);
    assert_ne!(phase(&temp), "complete");
    let save = run(
        &temp.0,
        &["save", "--root", "./work", "--store", ".checkpoints"],
    );
    assert_eq!(code_of(&save), "save/interrupted-restore-present");
    // The same command, run again, converges.
    let again = run(&temp.0, &args);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(files(&temp), saved());
    assert_eq!(phase(&temp), "complete");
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

#[allow(dead_code)]
fn unused(_: &Path) {}

// ---------------------------------------------------------------------------
// R12: a source that cannot be read in full is found before anything changes
// ---------------------------------------------------------------------------

#[test]
fn a_blob_the_store_has_lost_is_found_before_consent_rescue_or_any_change() {
    let temp = interrupted_load("resolve-lost-blob");
    let tree = files(&temp);
    let bytes = std::fs::read(temp.0.join(RECORD)).unwrap();
    // The checkpoint's file bytes live in the first pack (written by the first
    // save); the rescue copy's are in a later one. Lose the first.
    let mut packs: Vec<_> = std::fs::read_dir(temp.0.join(".checkpoints/objects/pack"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "pack"))
        .collect();
    packs.sort_by_key(|p| std::fs::metadata(p).unwrap().modified().unwrap());
    assert!(packs.len() >= 2, "{packs:?}");
    std::fs::remove_file(&packs[0]).unwrap();
    let before = store_bytes(&temp);
    for args in [
        vec!["load", "--continue", "--dry-run"],
        vec!["load", "--continue", "--yes", "--confirm-unusual"],
    ] {
        let out = run(&temp.0, &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(code_of(&out), "restore/source-unreadable", "{}", out.stderr);
        assert_nothing_changed(&temp, &tree, &bytes);
        assert_eq!(store_bytes(&temp), before, "no rescue head was made");
    }
    // The way back does not need that blob.
    let abort = run(&temp.0, &["load", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(abort.code, 0, "{}{}", abort.stdout, abort.stderr);
    assert_eq!(files(&temp), edited());
}

/// A load of a checkpoint with no files lane only moves the pointer, which is
/// what `save` and the next rescue are made against: it is refused too.
#[test]
fn a_pointer_only_load_is_refused_while_a_restore_is_interrupted() {
    let temp = interrupted_load("resolve-pointer-only");
    let publisher = checkpoint_store::Publisher::open(&temp.0.join(".checkpoints")).unwrap();
    checkpoint_store::checkpoint(
        &publisher,
        "resolve",
        "root",
        || 1_767_225_600_000,
        &checkpoint_store::CheckpointArgs {
            head: Some("side"),
            ..checkpoint_store::CheckpointArgs::new(vec![], "2026-08-25T12:00:00.000Z")
        },
    )
    .unwrap();
    let before = store_bytes(&temp);
    for args in [
        vec!["load", "side", "--yes"],
        vec!["load", "side", "--dry-run"],
    ] {
        let out = run(&temp.0, &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(code_of(&out), "restore/incomplete-restore-present");
        assert_eq!(store_bytes(&temp), before, "{args:?}");
    }
}

/// A restore that has rescued and not yet recorded anything leaves no record
/// for `save` to find; the guard is what tells `save` (and the head verbs)
/// that the tree is about to change under them.
#[test]
fn save_and_the_head_verbs_are_refused_while_a_restore_is_running_before_its_record_exists() {
    // Every restore verb holds the guard for the length of its run.
    let runs: [&[&str]; 3] = [
        &LOAD_YES,
        &[
            "restore-files",
            "main",
            "--root",
            "./work",
            "--yes",
            "--confirm-unusual",
        ],
        &[
            "take",
            "main",
            "--root",
            "./work",
            "--yes",
            "--confirm-unusual",
            "--",
            "a.txt",
        ],
    ];
    for running in runs {
        let temp = project("resolve-running-no-record");
        edit_all(&temp);
        let mut seen = Vec::new();
        let out = run_paused(&temp.0, "restore:rescued-before-intent", running, || {
            assert!(!temp.0.join(RECORD).exists());
            for args in [
                vec!["save", "--root", "./work", "--store", ".checkpoints"],
                vec!["fork", "main", "side", "--yes"],
                vec!["undo"],
            ] {
                let other = run(&temp.0, &args);
                seen.push((args.join(" "), other.code, code_of(&other)));
            }
        });
        assert_eq!(out.code, 0, "{running:?}: {}{}", out.stdout, out.stderr);
        for (cmd, code, refusal) in &seen {
            assert_eq!(*code, 1, "{running:?}: {cmd}");
            assert_eq!(
                refusal, "restore/another-restore-running",
                "{running:?}: {cmd}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// S2 (PR #4 review 1, item 1): a late edit between the rescue and the change
// ---------------------------------------------------------------------------

/// The rescue heads made since `before`, read back (listing heads is refused
/// while a restore is interrupted, so this is called once the record is
/// released).
pub(super) fn rescues_made_since(
    temp: &TempDir,
    before: &[String],
) -> Vec<BTreeMap<String, String>> {
    rescue_heads(temp)
        .iter()
        .filter(|h| !before.contains(h))
        .map(|h| rescue_contents(temp, h))
        .collect()
}

pub(super) fn assert_stopped_untouched(out: &Outcome, file: &str) {
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(out),
        "restore/changed-after-rescue",
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains(file), "{}", out.stderr);
    assert!(
        out.stderr
            .contains("This path was not deleted or overwritten"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("--continue"), "{}", out.stderr);
    // The sentence that names the rescue starts a new sentence.
    assert!(
        out.stderr
            .contains(". This attempt had already saved the tree"),
        "{}",
        out.stderr
    );
}

/// Some rescue holds `file` as `text`.
pub(super) fn some_rescue_holds(
    rescues: &[BTreeMap<String, String>],
    file: &str,
    text: &str,
) -> bool {
    rescues
        .iter()
        .any(|r| r.get(file).map(String::as_str) == Some(text))
}

/// The reviewer's repro. A `--continue` rescues the tree, then (paused just
/// before the unlink) the person edits `extra.txt`, a file the restore is about
/// to delete. The edit is in no rescue, so the file must be left alone, the
/// refusal must say which file and that it was not touched, and the record
/// must stay so the next `--continue` rescues the edit and carries on.
/// (Fails on 73aa206: the edit was deleted and the run reported success.)
#[test]
fn a_file_edited_after_the_rescue_is_not_deleted_by_continue() {
    let temp = interrupted_load("s2-delete-continue");
    write(&temp, "extra.txt", "user extra\n");
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "restore:resolved-before-unlink", &args, || {
        write(&temp, "extra.txt", "LATE EDIT\n");
    });
    assert_stopped_untouched(&out, "extra.txt");
    assert_eq!(files(&temp)["extra.txt"], "LATE EDIT\n");
    assert_ne!(phase(&temp), "complete");

    let again = run(&temp.0, &args);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(files(&temp), saved());
    // The stopped pass's rescue holds what it saw; the next one holds the edit.
    let rescues = rescues_made_since(&temp, &[]);
    assert!(
        some_rescue_holds(&rescues, "extra.txt", "user extra\n"),
        "{rescues:?}"
    );
    assert!(
        some_rescue_holds(&rescues, "extra.txt", "LATE EDIT\n"),
        "{rescues:?}"
    );
}

/// The overwrite side: the person edits files after the new rescue and before
/// the replacing rename (paused after the blob is read and checked).
#[test]
fn a_file_edited_after_the_rescue_is_not_overwritten_by_continue() {
    let temp = interrupted_load("s2-overwrite-continue");
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "materialize:before-file-publish", &args, || {
        for name in ["b.txt", "c.txt", "dir/d.txt"] {
            write(&temp, name, &format!("LATE EDIT {name}\n"));
        }
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/changed-after-rescue",
        "{}",
        out.stderr
    );
    assert!(
        out.stderr
            .contains("This path was not deleted or overwritten"),
        "{}",
        out.stderr
    );
    // Nothing the person wrote was replaced.
    let now = files(&temp);
    for name in ["b.txt", "c.txt", "dir/d.txt"] {
        assert_eq!(now[name], format!("LATE EDIT {name}\n"), "{now:?}");
    }
    assert_ne!(phase(&temp), "complete");
    let again = run(&temp.0, &args);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(files(&temp), saved());
    let rescues = rescues_made_since(&temp, &[]);
    for name in ["b.txt", "c.txt", "dir/d.txt"] {
        assert!(
            some_rescue_holds(&rescues, name, &format!("LATE EDIT {name}\n")),
            "{name}: {rescues:?}"
        );
    }
}

/// The same for `--abort`, which puts the pre-restore tree back over the
/// files the restore had already switched.
#[test]
fn a_file_edited_after_the_rescue_is_not_overwritten_by_abort() {
    let temp = interrupted_load("s2-overwrite-abort");
    let args = ["load", "--abort", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "materialize:before-file-publish", &args, || {
        write(&temp, "a.txt", "LATE EDIT a.txt\n");
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/changed-after-rescue",
        "{}",
        out.stderr
    );
    assert_eq!(files(&temp)["a.txt"], "LATE EDIT a.txt\n");
    let again = run(&temp.0, &args);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(files(&temp), edited());
    let rescues = rescues_made_since(&temp, &[]);
    assert!(
        some_rescue_holds(&rescues, "a.txt", "LATE EDIT a.txt\n"),
        "{rescues:?}"
    );
}

/// Not only resolutions: an ordinary `load` loses the same edit the same way.
#[test]
fn an_ordinary_load_does_not_delete_or_overwrite_a_file_edited_after_its_rescue() {
    // Delete.
    let temp = project("s2-plain-delete");
    edit_all(&temp);
    write(&temp, "extra.txt", "user extra\n");
    let out = run_paused(&temp.0, "restore:resolved-before-unlink", &LOAD_YES, || {
        write(&temp, "extra.txt", "LATE EDIT\n");
    });
    assert_stopped_untouched(&out, "extra.txt");
    assert_eq!(files(&temp)["extra.txt"], "LATE EDIT\n");
    assert_ne!(phase(&temp), "complete");

    // Overwrite.
    let temp = project("s2-plain-overwrite");
    edit_all(&temp);
    let out = run_paused(
        &temp.0,
        "materialize:before-file-publish",
        &LOAD_YES,
        || {
            for name in ["a.txt", "b.txt", "c.txt", "dir/d.txt"] {
                write(&temp, name, &format!("LATE EDIT {name}\n"));
            }
        },
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/changed-after-rescue",
        "{}",
        out.stderr
    );
    let now = files(&temp);
    for name in ["a.txt", "b.txt", "c.txt", "dir/d.txt"] {
        assert_eq!(now[name], format!("LATE EDIT {name}\n"), "{now:?}");
    }
}

/// A file created after the rescue, where the restore would write (nothing was
/// there when the rescue was taken): also not replaced.
#[test]
fn a_file_created_after_the_rescue_where_the_restore_writes_is_not_replaced() {
    let temp = project("s2-created-late");
    std::fs::remove_file(temp.0.join("work/c.txt")).unwrap();
    let out = run_paused(
        &temp.0,
        "materialize:before-file-publish",
        &LOAD_YES,
        || {
            write(&temp, "c.txt", "LATE CREATED\n");
        },
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/changed-after-rescue",
        "{}",
        out.stderr
    );
    assert_eq!(files(&temp)["c.txt"], "LATE CREATED\n");
}

/// Give `rel` an old modification time (an hour ago), so the file is not
/// "recently modified" and the stamp alone has to settle it on Linux.
fn age(temp: &TempDir, rel: &str) {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(temp.0.join("work").join(rel))
        .unwrap();
    file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
        .unwrap();
}

/// An edit of the SAME SIZE whose modification time is put back to what it was
/// (what an editor that preserves times, or `touch -r`, leaves): the size and
/// the times say "unchanged". Linux's change time cannot be put back, and on
/// Windows the content is compared, so it is caught on both.
#[test]
fn a_same_size_edit_with_the_old_modification_time_put_back_is_still_caught() {
    let temp = interrupted_load("s2-forged-mtime");
    write(&temp, "extra.txt", "user extra\n");
    age(&temp, "extra.txt");
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "restore:resolved-before-unlink", &args, || {
        write(&temp, "extra.txt", "LATE EDIT!\n");
        age(&temp, "extra.txt");
    });
    assert_stopped_untouched(&out, "extra.txt");
    assert_eq!(files(&temp)["extra.txt"], "LATE EDIT!\n");
}

/// The other half of the claim: a file that did NOT change is deleted as
/// before, old or recent, so the check costs a restore nothing when nobody
/// touched anything.
#[test]
fn an_untouched_file_is_still_deleted_and_overwritten() {
    for old in [false, true] {
        let temp = interrupted_load("s2-untouched");
        write(&temp, "extra.txt", "user extra\n");
        if old {
            age(&temp, "extra.txt");
            age(&temp, "b.txt");
        }
        let out = run(
            &temp.0,
            &["load", "--continue", "--yes", "--confirm-unusual"],
        );
        assert_eq!(out.code, 0, "old={old}: {}{}", out.stdout, out.stderr);
        assert_eq!(files(&temp), saved());
    }
}

/// A name that is a symlink when the rescue is taken and a different symlink
/// (or a file) when the restore gets to it is not unlinked.
#[cfg(unix)]
#[test]
fn a_link_swapped_after_the_rescue_is_not_deleted() {
    let temp = interrupted_load("s2-link-swapped");
    let work = temp.0.join("work");
    std::os::unix::fs::symlink("elsewhere-1", work.join("ln")).unwrap();
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "restore:resolved-before-unlink", &args, || {
        std::fs::remove_file(work.join("ln")).unwrap();
        std::os::unix::fs::symlink("elsewhere-2", work.join("ln")).unwrap();
    });
    assert_stopped_untouched(&out, "ln");
    assert_eq!(
        std::fs::read_link(work.join("ln")).unwrap(),
        PathBuf::from("elsewhere-2")
    );
    // And replaced by a regular file with the same name.
    let temp = interrupted_load("s2-link-to-file");
    let work = temp.0.join("work");
    std::os::unix::fs::symlink("elsewhere-1", work.join("ln")).unwrap();
    let out = run_paused(&temp.0, "restore:resolved-before-unlink", &args, || {
        std::fs::remove_file(work.join("ln")).unwrap();
        std::fs::write(work.join("ln"), "now a file\n").unwrap();
    });
    assert_stopped_untouched(&out, "ln");
    assert_eq!(
        std::fs::read_to_string(work.join("ln")).unwrap(),
        "now a file\n"
    );
}

/// A hard link to the file being deleted went away after the rescue: that
/// moves the file's change time and says nothing about its content, so it
/// neither stops the delete nor lets a real edit through.
#[cfg(unix)]
#[test]
fn another_name_of_a_hard_linked_file_going_does_not_stop_the_delete() {
    let temp = interrupted_load("s2-hardlink");
    let work = temp.0.join("work");
    write(&temp, "extra.txt", "user extra\n");
    age(&temp, "extra.txt");
    std::fs::hard_link(work.join("extra.txt"), work.join("extra-link.txt")).unwrap();
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "restore:resolved-before-unlink", &args, || {
        std::fs::remove_file(work.join("extra-link.txt")).unwrap();
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(files(&temp), saved());

    let temp = interrupted_load("s2-hardlink-edit");
    let work = temp.0.join("work");
    write(&temp, "extra.txt", "user extra\n");
    age(&temp, "extra.txt");
    std::fs::hard_link(work.join("extra.txt"), work.join("extra-link.txt")).unwrap();
    let out = run_paused(&temp.0, "restore:resolved-before-unlink", &args, || {
        std::fs::write(work.join("extra.txt"), "LATE EDIT!\n").unwrap();
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/changed-after-rescue",
        "{}",
        out.stderr
    );
}

// ---------------------------------------------------------------------------
// S3 (PR #4 review 1, item 2): a record whose directory is gone has a way out
// ---------------------------------------------------------------------------

/// What every refusal that can strand a record must say: the exact record
/// path, to rename it and keep it, and which rescue head holds what.
fn assert_names_the_way_out(temp: &TempDir, text: &str) {
    let record = temp
        .0
        .join(".checkpoints")
        .join("restore")
        .join("restore-intent.json");
    let shown = record.display().to_string();
    let shown = shown.strip_prefix(r"\\?\").unwrap_or(&shown);
    assert!(text.contains(shown), "no record path {shown}: {text}");
    assert!(text.contains("rename"), "{text}");
    assert!(text.contains("keep"), "{text}");
    assert!(text.contains("restore-intent.json.kept"), "{text}");
    // PR #4 review 2, item 4: the by-hand restore needs the flag for a moved
    // directory, and a record moved aside leaves a tree that may be half
    // restored, which `ckpt save` would record.
    assert!(text.contains("--accept-different-root"), "{text}");
    assert!(text.contains("HALF RESTORED"), "{text}");
    assert!(text.contains("`ckpt save`"), "{text}");
    assert!(text.contains("ckpt restore-files"), "{text}");
    let head = field(&self::record(temp), &["rescue_head"])
        .as_str()
        .unwrap()
        .to_string();
    assert!(text.contains(&head), "no rescue head {head}: {text}");
    assert!(
        text.contains("before the restore began"),
        "does not say what the head holds: {text}"
    );
}

/// After the by-hand step (rename the record, keep it) the store works again
/// and the rescue head still holds the tree as it was.
fn follow_the_way_out(temp: &TempDir, tree_arg: &str, rescued_a: &str) {
    let record = temp.0.join(RECORD);
    let kept = temp.0.join(format!("{RECORD}.kept"));
    let head = field(&self::record(temp), &["rescue_head"])
        .as_str()
        .unwrap()
        .to_string();
    std::fs::rename(&record, &kept).unwrap();
    let save = run(
        &temp.0,
        &["save", "--root", tree_arg, "--store", ".checkpoints"],
    );
    assert_eq!(save.code, 0, "{}{}", save.stdout, save.stderr);
    let held = rescue_contents(temp, &head);
    assert_eq!(held["a.txt"], rescued_a);
}

#[test]
fn a_root_that_was_moved_deleted_or_recreated_has_a_named_way_out() {
    // Moved.
    let temp = interrupted_load("s3-moved");
    std::fs::rename(temp.0.join("work"), temp.0.join("work-moved")).unwrap();
    for args in [
        vec!["load", "--abort", "--dry-run"],
        vec!["load", "--continue", "--dry-run"],
        vec!["load", "--abort", "--yes", "--confirm-unusual"],
        vec!["load", "--continue", "--yes", "--confirm-unusual"],
    ] {
        let out = run(&temp.0, &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(code_of(&out), "restore/root-missing", "{}", out.stderr);
        assert!(!out.stderr.contains("open root failed"), "{}", out.stderr);
        assert!(out.stderr.contains("Nothing was changed"), "{}", out.stderr);
        assert_names_the_way_out(&temp, &out.stderr);
    }
    // Everything else stays blocked, with the same words.
    let blocked = run(
        &temp.0,
        &["save", "--root", "./work-moved", "--store", ".checkpoints"],
    );
    assert_eq!(code_of(&blocked), "save/interrupted-restore-present");
    assert_names_the_way_out(&temp, &blocked.stderr);
    follow_the_way_out(&temp, "./work-moved", "edited a.txt\n");

    // Deleted (the test removes its own scratch tree).
    let temp = interrupted_load("s3-deleted");
    std::fs::remove_dir_all(temp.0.join("work")).unwrap();
    let out = run(&temp.0, &["load", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(code_of(&out), "restore/root-missing", "{}", out.stderr);
    assert_names_the_way_out(&temp, &out.stderr);

    // Recreated: a different directory under the same name.
    let temp = interrupted_load("s3-recreated");
    std::fs::rename(temp.0.join("work"), temp.0.join("work-old")).unwrap();
    std::fs::create_dir(temp.0.join("work")).unwrap();
    for args in [
        vec!["load", "--abort", "--dry-run"],
        vec!["load", "--continue", "--yes", "--confirm-unusual"],
    ] {
        let out = run(&temp.0, &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(code_of(&out), "restore/root-changed", "{}", out.stderr);
        assert_names_the_way_out(&temp, &out.stderr);
    }
    // The new directory was not touched by either.
    assert!(files(&temp).is_empty());
    follow_the_way_out(&temp, "./work-old", "edited a.txt\n");
}

/// The three verbs say the same thing, and `--json` carries it as `recover`.
#[test]
fn the_way_out_is_the_same_for_take_and_restore_files_and_in_the_machine_output() {
    let temp = interrupted_load("s3-json");
    std::fs::rename(temp.0.join("work"), temp.0.join("work-moved")).unwrap();
    let out = run(&temp.0, &["load", "--abort", "--dry-run", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    assert_eq!(
        field(&doc, &["code"]).as_str(),
        Some("restore/root-missing"),
        "{}",
        out.stdout
    );
    assert_names_the_way_out(
        &temp,
        field(&doc, &["details", "recover"]).as_str().unwrap(),
    );

    let temp = interrupted_take("s3-take");
    std::fs::rename(temp.0.join("work"), temp.0.join("work-moved")).unwrap();
    for flag in ["--continue", "--abort"] {
        let out = run(&temp.0, &["take", flag, "--dry-run"]);
        assert_eq!(
            code_of(&out),
            "restore/root-missing",
            "{flag}: {}",
            out.stderr
        );
        assert_names_the_way_out(&temp, &out.stderr);
    }

    let temp = project("s3-restore-files");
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
    std::fs::rename(temp.0.join("work"), temp.0.join("work-moved")).unwrap();
    for flag in ["--continue", "--abort"] {
        let out = run(&temp.0, &["restore-files", flag, "--dry-run"]);
        assert_eq!(
            code_of(&out),
            "restore/root-missing",
            "{flag}: {}",
            out.stderr
        );
        assert_names_the_way_out(&temp, &out.stderr);
    }
}

// ---------------------------------------------------------------------------
// R8 (PR #4 review 1, item 3): a restore cannot begin in the middle of a save
// ---------------------------------------------------------------------------

/// `save` checked for a restore only at entry, so a restore that began after
/// the check could rewrite the tree while the save was walking it and the
/// checkpoint would record half of one tree and half of another. The save now
/// holds the restore guard (shared) for its whole run. Paused after the tree
/// has been listed and before any file is read, every kind of restore is
/// refused, a dry run is not, and the save records the tree it started with.
#[test]
fn a_restore_cannot_begin_while_a_save_is_capturing() {
    let temp = project("r8-save");
    edit_all(&temp);
    let before = files(&temp);
    let save = ["save", "--root", "./work", "--store", ".checkpoints"];
    let mut seen: Vec<(String, i32, String)> = Vec::new();
    let out = run_paused(&temp.0, "save:walked-before-read", &save, || {
        let attempts: [&[&str]; 3] = [
            &LOAD_YES,
            &[
                "restore-files",
                "main",
                "--root",
                "./work",
                "--yes",
                "--confirm-unusual",
            ],
            &[
                "take",
                "main",
                "--root",
                "./work",
                "--yes",
                "--confirm-unusual",
                "--",
                "a.txt",
            ],
        ];
        for args in attempts {
            let other = run(&temp.0, args);
            seen.push((args.join(" "), other.code, code_of(&other)));
        }
        // Looking is not excluded: a dry run beside a save, and beside
        // another dry run.
        for args in [
            vec!["load", "main", "--root", "./work", "--dry-run"],
            vec!["restore-files", "main", "--root", "./work", "--dry-run"],
        ] {
            let look = run(&temp.0, &args);
            seen.push((
                format!("{} (dry)", args.join(" ")),
                look.code,
                code_of(&look),
            ));
        }
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    for (cmd, code, refusal) in &seen {
        if cmd.ends_with("(dry)") {
            assert_eq!(*code, 0, "{cmd}: {refusal}");
        } else {
            assert_eq!(*code, 1, "{cmd}");
            assert_eq!(refusal, "restore/another-restore-running", "{cmd}");
        }
    }
    assert_eq!(files(&temp), before, "no restore touched the tree");
    // And the guard is released when the save ends.
    let after = run(&temp.0, &LOAD_YES);
    assert_eq!(after.code, 0, "{}{}", after.stdout, after.stderr);
}

/// The same for a head change (`fork`, which holds the store lock and is
/// paused before it creates the head): the guard is held for the operation.
#[test]
fn a_restore_cannot_begin_while_a_head_is_being_changed() {
    let temp = project("r8-head");
    edit_all(&temp);
    let before = files(&temp);
    let mut refused = None;
    let out = run_paused(
        &temp.0,
        "fork:under-lock-pre-create",
        &["fork", "main", "side", "--yes"],
        || {
            let other = run_bounded(&temp.0, &LOAD_YES, 20);
            refused = Some((other.code, code_of(&other)));
        },
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        refused,
        Some((1, "restore/another-restore-running".to_string()))
    );
    assert_eq!(files(&temp), before);
}

// ---------------------------------------------------------------------------
// S4 reports (PR #4 review 1, item 3)
// ---------------------------------------------------------------------------

/// A `--continue` that stops after it took its rescue says where the rescue
/// is, in the words and in `--json`, and the record lists it.
#[test]
fn a_failed_resolution_names_the_rescue_head_it_already_made() {
    let temp = interrupted_load("s4-names-rescue");
    write(&temp, "extra.txt", "user extra\n");
    let args = ["load", "--continue", "--yes", "--confirm-unusual", "--json"];
    let out = run_paused(&temp.0, "restore:resolved-before-unlink", &args, || {
        write(&temp, "extra.txt", "LATE EDIT\n");
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    let head = field(&doc, &["details", "rescue_head"])
        .as_str()
        .expect("the failure names the head")
        .to_string();
    assert!(head.starts_with("pre-load-"), "{head}");
    let message = field(&doc, &["message"]).as_str().unwrap();
    assert!(
        message.contains(&format!("head \"{head}\"")) && message.contains("had already saved"),
        "{message}"
    );
    // It is the head the record lists for this pass.
    let rec = record(&temp);
    let later = field(&rec, &["lineage", "later_rescues"])
        .as_array()
        .unwrap();
    assert_eq!(later.len(), 1);
    assert_eq!(
        field(&later[0], &["rescue_head"]).as_str(),
        Some(head.as_str())
    );

    // The second, human, form of the same. (The harness' rendezvous files are
    // named by process; clear the first run's so the second really pauses.)
    for name in ["pause-signal", "pause-release"] {
        let _ = std::fs::remove_file(temp.0.join(format!("{name}-{}", std::process::id())));
    }
    write(&temp, "extra.txt", "user extra again\n");
    let out = run_paused(
        &temp.0,
        "restore:resolved-before-unlink",
        &["load", "--continue", "--yes", "--confirm-unusual"],
        || write(&temp, "extra.txt", "LATE EDIT 2\n"),
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains(
            "had already saved the tree as it was just before it began on head \"pre-load-"
        ) && out
            .stderr
            .contains("`--abort` still goes back to the tree before the first restore"),
        "{}",
        out.stderr
    );
}

/// `--abort` says which rescues it is standing on, including the ones the
/// passes before it took.
#[test]
fn abort_lists_every_rescue_the_record_keeps() {
    let temp = interrupted_load("s4-abort-lists");
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    // A pass that stops after its rescue (the tree changed under the verify).
    let out = run_paused(&temp.0, "restore:written-before-verify", &args, || {
        write(
            &temp,
            "c.txt",
            "someone else wrote this
",
        );
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let rec = record(&temp);
    let first = field(&rec, &["rescue_head"]).as_str().unwrap().to_string();
    let notes = field(&rec, &["lineage", "later_rescues"])
        .as_array()
        .unwrap();
    assert_eq!(notes.len(), 1);
    let second = field(&notes[0], &["rescue_head"])
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(first, second);

    for flags in [vec!["--dry-run"], vec!["--yes", "--confirm-unusual"]] {
        let mut command = vec!["load", "--abort"];
        command.extend(flags.iter());
        let out = run(&temp.0, &command);
        assert_eq!(out.code, 0, "{command:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stdout.contains("rescues already kept for this restore"),
            "{}",
            out.stdout
        );
        // The checkpoint is the id after the `@` of the recorded reference,
        // whole; it used to print the first eight letters of the head's NAME.
        let serial = |reference: &JsonValue| {
            reference
                .as_str()
                .unwrap()
                .rsplit_once('@')
                .map(|(_, serial)| serial.to_string())
                .expect("a recorded rescue is <head>@<serial>")
        };
        let first_id = serial(field(&rec, &["rescue_ref"]));
        let second_id = serial(field(&notes[0], &["rescue_ref"]));
        assert!(
            out.stdout.contains(&format!(
                "before the restore began: head \"{first}\" (checkpoint {first_id})"
            )),
            "{}",
            out.stdout
        );
        assert!(
            out.stdout.contains(&format!(
                "before pass 2 of --continue/--abort began: head \"{second}\" (checkpoint {second_id})"
            )),
            "{}",
            out.stdout
        );
    }
}

/// `take --abort` says exactly what it puts back and what it leaves, and does
/// not call the target checkpoint "the rescue copy".
#[test]
fn take_abort_says_what_it_puts_back_and_what_it_leaves() {
    // A take into a directory that held files: the rescue copy exists.
    let temp = interrupted_take("s4-take-abort-words");
    let out = run(&temp.0, &["take", "--abort", "--dry-run"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("puts the 2 path(s) the take was taking back as they were before it began, from the rescue copy (checkpoint")
            && out.stdout.contains("LEFT where it is")
            && out.stdout.contains("a take never deletes"),
        "{}",
        out.stdout
    );
    assert!(
        !out.stdout
            .contains("the rescue copy of the interrupted take"),
        "{}",
        out.stdout
    );
    assert!(!out.stdout.contains("back to empty"), "{}", out.stdout);
    let done = run(&temp.0, &["take", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    assert!(
        done.stdout
            .contains("from the rescue copy taken before the interrupted take began ("),
        "{}",
        done.stdout
    );

    // A take into a directory that held NOTHING: no rescue copy exists, the
    // take's files stay, and nothing is called a rescue copy that is not.
    let temp = project("s4-take-abort-empty");
    std::fs::create_dir_all(temp.0.join("empty")).unwrap();
    let killed = run_crash(
        &temp.0,
        "restore:mid-write",
        &[
            "take",
            "main",
            "--root",
            "./empty",
            "--accept-different-root",
            "--yes",
            "--confirm-unusual",
            "--",
            "a.txt",
            "b.txt",
        ],
    );
    assert_ne!(killed.code, 0, "{}", killed.stderr);
    assert!(temp.0.join("empty/a.txt").exists());
    for flags in [
        vec!["--dry-run", "--accept-different-root"],
        vec!["--yes", "--confirm-unusual", "--accept-different-root"],
    ] {
        let mut command = vec!["take", "--abort"];
        command.extend(flags.iter());
        let out = run(&temp.0, &command);
        assert_eq!(out.code, 0, "{command:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stdout.contains("held nothing before the take began")
                && out
                    .stdout
                    .contains("so there is no rescue copy to put anything back from")
                && out.stdout.contains("LEFT where they are"),
            "{}",
            out.stdout
        );
        assert!(!out.stdout.contains("back to empty"), "{}", out.stdout);
        assert!(
            !out.stdout.contains("rescue copy of the interrupted take"),
            "{}",
            out.stdout
        );
        if !flags.contains(&"--dry-run") {
            assert!(
                out.stdout.contains(
                    "from nothing (the directory held nothing before the take began) (0 of them"
                ),
                "{}",
                out.stdout
            );
        }
    }
    // The files the take wrote are still there, as the headline said.
    assert!(temp.0.join("empty/a.txt").exists());
    let done = run(
        &temp.0,
        &["take", "--abort", "--dry-run", "--accept-different-root"],
    );
    // (the record is complete now: nothing left to resolve)
    assert_eq!(code_of(&done), "restore/nothing-to-resolve");
}

// ---------------------------------------------------------------------------
// Hardening (PR #4 review 1, item 4): the record is not believed on its word
// ---------------------------------------------------------------------------

fn rewrite_record(temp: &TempDir, change: impl FnOnce(String) -> String) -> Vec<u8> {
    let text = std::fs::read_to_string(temp.0.join(RECORD)).unwrap();
    let changed = change(text.clone());
    assert_ne!(changed, text, "the edit changed nothing");
    std::fs::write(temp.0.join(RECORD), &changed).unwrap();
    changed.into_bytes()
}

/// `--abort` puts back the checkpoint `lineage.rescue_id` names. That id must be
/// the tip of the rescue head the record names, or an ancestor of that tip.
#[test]
fn a_rescue_id_that_its_head_does_not_lead_to_is_refused() {
    let args_list: [&[&str]; 2] = [
        &["load", "--abort", "--dry-run"],
        &["load", "--abort", "--yes", "--confirm-unusual"],
    ];
    // (a) the id is another real checkpoint (the target), the reference says
    // otherwise; (b) both agree on the wrong checkpoint, so only the head can
    // tell; (c) the head is gone; (d) the record names no head.
    for (case, says) in [
        ("id-only", "different checkpoint"),
        ("id-and-reference", "forked from it"),
        ("ancestor-of-fork", "does not lead to it"),
        ("head-gone", "no longer exists"),
        ("no-head", "names no rescue head"),
    ] {
        let temp = if case == "ancestor-of-fork" {
            // Two saved checkpoints, so the one the rescue was forked from has a
            // parent of its own.
            let temp = project("h4-rescue-id-ancestor-of-fork");
            write(
                &temp,
                "a.txt",
                "second a
",
            );
            let save = run(
                &temp.0,
                &["save", "--root", "./work", "--store", ".checkpoints"],
            );
            assert_eq!(save.code, 0, "{}", save.stderr);
            edit_all(&temp);
            let crashed = run_crash(&temp.0, "restore:mid-write", &LOAD_YES);
            assert_ne!(crashed.code, 0, "{}", crashed.stderr);
            temp
        } else {
            interrupted_load(&format!("h4-rescue-id-{case}"))
        };
        let rec = record(&temp);
        let id = field(&rec, &["lineage", "rescue_id"])
            .as_str()
            .unwrap()
            .to_string();
        let target = field(&rec, &["lineage", "target_id"])
            .as_str()
            .unwrap()
            .to_string();
        let rescue_ref = field(&rec, &["rescue_ref"]).as_str().unwrap().to_string();
        let head = field(&rec, &["rescue_head"]).as_str().unwrap().to_string();
        let grandparent = {
            let text = std::fs::read_to_string(record_file_of(&temp, &target)).unwrap();
            text.find("\"parents\":[\"").map(|at| {
                let start = at + "\"parents\":[\"".len();
                text[start..start + 64].to_string()
            })
        };
        let bytes = rewrite_record(&temp, |text| match case {
            "ancestor-of-fork" => {
                let first = grandparent.clone().expect("the target has a parent");
                let (name, _) = rescue_ref.split_once('@').unwrap();
                text.replace(
                    &format!("\"rescue_id\": \"{id}\""),
                    &format!("\"rescue_id\": \"{first}\""),
                )
                .replace(
                    &format!("\"rescue_ref\": \"{rescue_ref}\""),
                    &format!("\"rescue_ref\": \"{name}@{}\"", &first[..8]),
                )
            }
            "id-only" => text.replace(
                &format!("\"rescue_id\": \"{id}\""),
                &format!("\"rescue_id\": \"{target}\""),
            ),
            "id-and-reference" => {
                let (name, _) = rescue_ref.split_once('@').unwrap();
                text.replace(
                    &format!("\"rescue_id\": \"{id}\""),
                    &format!("\"rescue_id\": \"{target}\""),
                )
                .replace(
                    &format!("\"rescue_ref\": \"{rescue_ref}\""),
                    &format!("\"rescue_ref\": \"{name}@{}\"", &target[..8]),
                )
            }
            "head-gone" => text.replace(
                &format!("\"rescue_head\": \"{head}\""),
                "\"rescue_head\": \"no-such-head\"",
            ),
            _ => text.replace(
                &format!("\"rescue_head\": \"{head}\""),
                "\"rescue_head\": null",
            ),
        });
        let tree = files(&temp);
        for args in args_list {
            let out = run(&temp.0, args);
            assert_eq!(out.code, 1, "{case} {args:?}: {}{}", out.stdout, out.stderr);
            assert_eq!(
                code_of(&out),
                "restore/rescue-unverified",
                "{case}: {}",
                out.stderr
            );
            assert!(out.stderr.contains("rename"), "{case}: {}", out.stderr);
            assert!(out.stderr.contains(says), "{case}: {}", out.stderr);
            assert!(
                out.stderr.contains("Nothing was changed"),
                "{case}: {}",
                out.stderr
            );
            assert_nothing_changed(&temp, &tree, &bytes);
        }
    }
}

/// The head may have moved on past the rescue (a child checkpoint on it): the
/// rescue is then an ancestor of the tip, and is trusted.
#[test]
fn a_rescue_that_is_an_ancestor_of_its_heads_tip_is_trusted() {
    let temp = interrupted_load("h4-ancestor");
    let head = field(&record(&temp), &["rescue_head"])
        .as_str()
        .unwrap()
        .to_string();
    let publisher = checkpoint_store::Publisher::open(&temp.0.join(".checkpoints")).unwrap();
    checkpoint_store::checkpoint(
        &publisher,
        "resolve",
        "root",
        || 1_767_225_600_000,
        &checkpoint_store::CheckpointArgs {
            head: Some(head.as_str()),
            ..checkpoint_store::CheckpointArgs::new(vec![], "2026-08-25T12:00:00.000Z")
        },
    )
    .unwrap();
    let out = run(&temp.0, &["load", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(files(&temp), edited());
}

/// A scope in the record is put through the validation a typed path gets.
#[test]
fn a_scope_in_the_record_is_validated_like_a_path_typed_on_the_command_line() {
    let cases = [
        ("a path outside the root", "\"../outside.txt\""),
        (
            "an absolute path elsewhere",
            "\"/etc/passwd\", \"C:/Windows/x.txt\"",
        ),
        ("protected metadata", "\".git/config\""),
        ("an empty scope", ""),
        ("not normalized", "\"dir//z.txt\", \"./dir/a.txt\""),
    ];
    for (label, scope) in cases {
        let temp = interrupted_take(&format!("h4-scope-{}", label.replace(' ', "-")));
        let bytes = rewrite_record(&temp, |text| {
            let start = text.find("\"scope\": [").unwrap() + "\"scope\": [".len();
            let end = start + text[start..].find(']').unwrap();
            format!("{}{}{}", &text[..start], scope, &text[end..])
        });
        let tree = files(&temp);
        for args in [
            vec!["take", "--abort", "--dry-run"],
            vec!["take", "--continue", "--dry-run"],
            vec!["take", "--abort", "--yes", "--confirm-unusual"],
        ] {
            let out = run(&temp.0, &args);
            assert_eq!(
                out.code, 1,
                "{label} {args:?}: {}{}",
                out.stdout, out.stderr
            );
            assert_eq!(
                code_of(&out),
                "restore/record-scope-invalid",
                "{label} {args:?}: {}",
                out.stderr
            );
            assert!(out.stderr.contains("rename"), "{label}: {}", out.stderr);
            assert_nothing_changed(&temp, &tree, &bytes);
        }
    }
}

// ---------------------------------------------------------------------------
// Mutation survivors of PR #4 (item 5)
// ---------------------------------------------------------------------------

/// The entry probe of `load`, `take` and `restore-files`: a dry run that starts
/// while a restore is running says so instead of printing a plan nobody can
/// run beside it. (Survivors: the probe removed from load, and from take.)
#[test]
fn a_dry_run_is_refused_while_a_restore_is_running() {
    let runs: [&[&str]; 3] = [
        &LOAD_YES,
        &[
            "restore-files",
            "main",
            "--root",
            "./work",
            "--yes",
            "--confirm-unusual",
        ],
        &[
            "take",
            "main",
            "--root",
            "./work",
            "--yes",
            "--confirm-unusual",
            "--",
            "a.txt",
        ],
    ];
    for running in runs {
        let temp = project("m5-dry-while-running");
        edit_all(&temp);
        let mut seen = Vec::new();
        let out = run_paused(&temp.0, "restore:rescued-before-intent", running, || {
            for dry in [
                vec!["load", "main", "--root", "./work", "--dry-run"],
                vec!["restore-files", "main", "--root", "./work", "--dry-run"],
                vec![
                    "take",
                    "main",
                    "--root",
                    "./work",
                    "--dry-run",
                    "--",
                    "a.txt",
                ],
            ] {
                let other = run(&temp.0, &dry);
                seen.push((dry.join(" "), other.code, code_of(&other)));
            }
        });
        assert_eq!(out.code, 0, "{running:?}: {}{}", out.stdout, out.stderr);
        for (cmd, code, refusal) in &seen {
            assert_eq!(*code, 1, "{running:?} / {cmd}");
            assert_eq!(
                refusal, "restore/another-restore-running",
                "{running:?} / {cmd}"
            );
        }
    }
}

/// R12 beyond `load`: a `take` or `restore-files` resolution whose source blobs
/// the store has lost is found before consent, rescue or any change. (Survivors:
/// `preflight_blobs` removed from take, and from restore-files.)
#[test]
fn a_take_or_restore_files_resolution_finds_a_lost_blob_before_anything_changes() {
    let lose_first_pack = |temp: &TempDir| {
        let mut packs: Vec<_> = std::fs::read_dir(temp.0.join(".checkpoints/objects/pack"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "pack"))
            .collect();
        packs.sort_by_key(|p| std::fs::metadata(p).unwrap().modified().unwrap());
        assert!(packs.len() >= 2, "{packs:?}");
        std::fs::remove_file(&packs[0]).unwrap();
    };
    // take
    let temp = interrupted_take("m5-take-lost-blob");
    let tree = files(&temp);
    let bytes = std::fs::read(temp.0.join(RECORD)).unwrap();
    lose_first_pack(&temp);
    let before = store_bytes(&temp);
    for args in [
        vec!["take", "--continue", "--dry-run"],
        vec!["take", "--continue", "--yes", "--confirm-unusual"],
    ] {
        let out = run(&temp.0, &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(code_of(&out), "restore/source-unreadable", "{}", out.stderr);
        assert_nothing_changed(&temp, &tree, &bytes);
        assert_eq!(store_bytes(&temp), before, "no rescue head was made");
    }
    // restore-files
    let temp = project("m5-rf-lost-blob");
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
    let tree = files(&temp);
    let bytes = std::fs::read(temp.0.join(RECORD)).unwrap();
    lose_first_pack(&temp);
    let before = store_bytes(&temp);
    for args in [
        vec!["restore-files", "--continue", "--dry-run"],
        vec!["restore-files", "--continue", "--yes", "--confirm-unusual"],
    ] {
        let out = run(&temp.0, &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(code_of(&out), "restore/source-unreadable", "{}", out.stderr);
        assert_nothing_changed(&temp, &tree, &bytes);
        assert_eq!(store_bytes(&temp), before, "no rescue head was made");
    }
}

/// R11. After a pass that stopped, the record's own rescue (`rescue_ref`,
/// `rescue_head`, `lineage.rescue_id`) is still the ORIGINAL one, not the
/// pass's, and `--abort` goes back to the tree before the first restore, not
/// to the half-switched tree the failed pass rescued. (Survivor: the intent's
/// rescue replaced by the new one.)
#[test]
fn a_stopped_pass_leaves_the_records_own_rescue_the_original_one() {
    let temp = interrupted_load("m5-r11");
    let before = record(&temp);
    let original = (
        field(&before, &["rescue_ref"])
            .as_str()
            .unwrap()
            .to_string(),
        field(&before, &["rescue_head"])
            .as_str()
            .unwrap()
            .to_string(),
        field(&before, &["lineage", "rescue_id"])
            .as_str()
            .unwrap()
            .to_string(),
    );
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "restore:written-before-verify", &args, || {
        write(&temp, "c.txt", "someone else wrote this\n");
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let after = record(&temp);
    assert_eq!(
        field(&after, &["rescue_ref"]).as_str(),
        Some(original.0.as_str())
    );
    assert_eq!(
        field(&after, &["rescue_head"]).as_str(),
        Some(original.1.as_str())
    );
    assert_eq!(
        field(&after, &["lineage", "rescue_id"]).as_str(),
        Some(original.2.as_str())
    );
    let later = field(&after, &["lineage", "later_rescues"])
        .as_array()
        .unwrap();
    assert_eq!(later.len(), 1);
    assert_ne!(
        field(&later[0], &["rescue_head"]).as_str(),
        Some(original.1.as_str())
    );
    assert_ne!(
        field(&later[0], &["rescue_ref"]).as_str(),
        Some(original.0.as_str())
    );
    // The tree the failed pass left is NOT what abort goes back to.
    write(&temp, "a.txt", "mine after the stopped pass\n");
    let abort = run(&temp.0, &["load", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(abort.code, 0, "{}{}", abort.stdout, abort.stderr);
    assert_eq!(files(&temp), edited());
}

/// R4 / `verify_outcome`: a path the plan deleted that is there again when the
/// tree is looked at is not "done": the record is kept. (Survivor: the check
/// that a deleted path is still gone.)
#[test]
fn a_deleted_file_that_reappears_before_the_final_look_keeps_the_record() {
    let temp = interrupted_load("m5-reappears");
    write(&temp, "extra.txt", "user extra\n");
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "restore:written-before-verify", &args, || {
        // `extra.txt` was deleted by the pass; a program writes it again.
        assert!(!temp.0.join("work/extra.txt").exists());
        write(&temp, "extra.txt", "it came back\n");
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/outcome-unverified",
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("extra.txt"), "{}", out.stderr);
    assert_ne!(phase(&temp), "complete");
    // The next pass rescues it and finishes.
    let again = run(&temp.0, &args);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(files(&temp), saved());
    assert_eq!(phase(&temp), "complete");
}

/// `continue_run` reads the target's manifest before anything is planned, so a
/// target whose manifest is gone is `restore/target-damaged` with `--abort` as
/// the way out (not whatever error planning would trip on later). (Survivor:
/// the manifest read removed from `continue_run`.)
#[test]
fn a_target_whose_manifest_is_gone_is_target_damaged_and_abort_still_works() {
    let temp = interrupted_load("m5-target-manifest");
    let rec = record(&temp);
    let target = field(&rec, &["lineage", "target_id"])
        .as_str()
        .unwrap()
        .to_string();
    let text = std::fs::read_to_string(record_file_of(&temp, &target)).unwrap();
    let at = text.find("\"manifest_hash\":\"").unwrap() + "\"manifest_hash\":\"".len();
    let hash = &text[at..at + 64];
    let object = temp
        .0
        .join(".checkpoints/objects")
        .join(&hash[..2])
        .join(hash);
    assert!(object.exists(), "{object:?}");
    std::fs::remove_file(&object).unwrap();
    let tree = files(&temp);
    let bytes = std::fs::read(temp.0.join(RECORD)).unwrap();
    for args in [
        vec!["load", "--continue", "--dry-run"],
        vec!["load", "--continue", "--yes", "--confirm-unusual"],
    ] {
        let out = run(&temp.0, &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(code_of(&out), "restore/target-damaged", "{}", out.stderr);
        assert!(out.stderr.contains("load --abort"), "{}", out.stderr);
        assert_nothing_changed(&temp, &tree, &bytes);
    }
    let abort = run(&temp.0, &["load", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(abort.code, 0, "{}{}", abort.stdout, abort.stderr);
    assert_eq!(files(&temp), edited());
}

// ---------------------------------------------------------------------------
// Review 1: more proofs for the fixes themselves
// ---------------------------------------------------------------------------

/// The look at each path is taken BEFORE the rescue: an edit made after the
/// rescue was taken and before the intent was recorded is still caught at the
/// unlink. (A look taken after the rescue would not see the edit as a change.)
#[test]
fn an_edit_between_the_rescue_and_the_intent_is_caught_at_the_unlink() {
    let temp = project("s2-order");
    edit_all(&temp);
    write(&temp, "extra.txt", "user extra\n");
    let out = run_paused(&temp.0, "restore:rescued-before-intent", &LOAD_YES, || {
        write(&temp, "extra.txt", "EDITED AFTER THE RESCUE\n");
        write(&temp, "b.txt", "EDITED AFTER THE RESCUE\n");
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/changed-after-rescue",
        "{}",
        out.stderr
    );
    let now = files(&temp);
    assert_eq!(now["b.txt"], "EDITED AFTER THE RESCUE\n");
    if now.contains_key("extra.txt") {
        assert_eq!(now["extra.txt"], "EDITED AFTER THE RESCUE\n");
    }
}

/// The way out names every rescue head, the later passes' included.
#[test]
fn the_way_out_names_the_heads_of_the_later_passes_too() {
    let temp = interrupted_load("s3-all-heads");
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "restore:written-before-verify", &args, || {
        write(&temp, "c.txt", "someone else wrote this\n");
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let rec = record(&temp);
    let first = field(&rec, &["rescue_head"]).as_str().unwrap().to_string();
    let notes = field(&rec, &["lineage", "later_rescues"])
        .as_array()
        .unwrap();
    let second = field(&notes[0], &["rescue_head"])
        .as_str()
        .unwrap()
        .to_string();
    std::fs::rename(temp.0.join("work"), temp.0.join("work-moved")).unwrap();
    let out = run(&temp.0, &["load", "--abort", "--dry-run"]);
    assert_eq!(code_of(&out), "restore/root-missing", "{}", out.stderr);
    assert!(
        out.stderr.contains(&format!("head \"{first}\"")),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains(&format!("head \"{second}\"")),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("pass 2"), "{}", out.stderr);
}

/// R8 for every command that holds the store lock: a restore started while one
/// is working is refused, whichever command it is. (Survivors would be a verb
/// that checks the guard at entry and then lets it go.)
#[test]
fn a_restore_cannot_begin_under_any_command_that_saves_or_moves_a_head() {
    // `save` is covered by its own test; these are the head verbs.
    let commands: [(&str, &[&str]); 5] = [
        ("fork", &["fork", "main", "other", "--yes"]),
        ("delete", &["delete", "side"]),
        ("overwrite", &["overwrite", "side", "main", "--yes"]),
        ("undo", &["undo"]),
        ("redo", &["redo"]),
    ];
    for (name, args) in commands {
        let temp = project(&format!("r8-verb-{name}"));
        // A second head to act on, and a second checkpoint so undo has a past.
        assert_eq!(run(&temp.0, &["fork", "main", "side", "--yes"]).code, 0);
        write(&temp, "a.txt", "second\n");
        let save = run(
            &temp.0,
            &[
                "save",
                "--root",
                "./work",
                "--store",
                ".checkpoints",
                "-m",
                "two",
            ],
        );
        assert_eq!(save.code, 0, "{}{}", save.stdout, save.stderr);
        if name == "redo" {
            assert_eq!(run(&temp.0, &["undo"]).code, 0);
        }
        let tree = files(&temp);
        let mut refused = None;
        let out = run_paused(&temp.0, "store:lock-held-before-work", args, || {
            let other = run_bounded(&temp.0, &LOAD_YES, 20);
            refused = Some((other.code, code_of(&other)));
        });
        assert_eq!(out.code, 0, "{name}: {}{}", out.stdout, out.stderr);
        assert_eq!(
            refused,
            Some((1, "restore/another-restore-running".to_string())),
            "{name}"
        );
        let _ = tree;
    }
}

/// A `load` that only moves the pointer holds the guard across the head move.
#[test]
fn a_restore_cannot_begin_while_a_pointer_only_load_moves_the_head() {
    let temp = project("r8-pointer-only");
    let publisher = checkpoint_store::Publisher::open(&temp.0.join(".checkpoints")).unwrap();
    checkpoint_store::checkpoint(
        &publisher,
        "resolve",
        "root",
        || 1_767_225_600_000,
        &checkpoint_store::CheckpointArgs {
            head: Some("side"),
            ..checkpoint_store::CheckpointArgs::new(vec![], "2026-08-25T12:00:00.000Z")
        },
    )
    .unwrap();
    let mut refused = None;
    let out = run_paused(
        &temp.0,
        "store:lock-held-before-work",
        &["load", "side", "--yes"],
        || {
            let other = run_bounded(&temp.0, &LOAD_YES, 20);
            refused = Some((other.code, code_of(&other)));
        },
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        refused,
        Some((1, "restore/another-restore-running".to_string()))
    );
}

/// The link side of the write pass: a symlink the checkpoint holds replaces
/// whatever is at its name, and the replaced entry must be what the rescue
/// held (a link with that target). A name that became a regular file, or a
/// link with another target, after the rescue is not replaced.
#[cfg(unix)]
#[test]
fn a_link_is_not_written_over_an_entry_that_changed_after_the_rescue() {
    // Saved: `ln` -> `a.txt`. On disk when the restore starts: `ln` -> `old`.
    for late in ["file", "other-link"] {
        let temp = TempDir::new(&format!("s2-link-write-{late}"));
        write(&temp, "a.txt", "saved a\n");
        let work = temp.0.join("work");
        std::os::unix::fs::symlink("a.txt", work.join("ln")).unwrap();
        assert_eq!(run(&temp.0, &["init", "--project", "resolve"]).code, 0);
        let save = run(
            &temp.0,
            &["save", "--root", "./work", "--store", ".checkpoints"],
        );
        assert_eq!(save.code, 0, "{}", save.stderr);
        std::fs::remove_file(work.join("ln")).unwrap();
        std::os::unix::fs::symlink("old", work.join("ln")).unwrap();
        let out = run_paused(&temp.0, "materialize:pre-link-publish", &LOAD_YES, || {
            std::fs::remove_file(work.join("ln")).unwrap();
            if late == "file" {
                std::fs::write(work.join("ln"), "LATE FILE\n").unwrap();
            } else {
                std::os::unix::fs::symlink("newer", work.join("ln")).unwrap();
            }
        });
        assert_eq!(out.code, 1, "{late}: {}{}", out.stdout, out.stderr);
        assert_eq!(
            code_of(&out),
            "restore/changed-after-rescue",
            "{late}: {}",
            out.stderr
        );
        assert!(
            out.stderr
                .contains("This path was not deleted or overwritten"),
            "{late}: {}",
            out.stderr
        );
        if late == "file" {
            assert_eq!(
                std::fs::read_to_string(work.join("ln")).unwrap(),
                "LATE FILE\n"
            );
        } else {
            assert_eq!(
                std::fs::read_link(work.join("ln")).unwrap(),
                PathBuf::from("newer")
            );
        }
    }
}

/// And untouched, the link is replaced as before.
#[cfg(unix)]
#[test]
fn an_untouched_link_is_still_rewritten() {
    let temp = TempDir::new("s2-link-untouched");
    write(&temp, "a.txt", "saved a\n");
    let work = temp.0.join("work");
    std::os::unix::fs::symlink("a.txt", work.join("ln")).unwrap();
    assert_eq!(run(&temp.0, &["init", "--project", "resolve"]).code, 0);
    assert_eq!(
        run(
            &temp.0,
            &["save", "--root", "./work", "--store", ".checkpoints"]
        )
        .code,
        0
    );
    std::fs::remove_file(work.join("ln")).unwrap();
    std::os::unix::fs::symlink("old", work.join("ln")).unwrap();
    let out = run(&temp.0, &LOAD_YES);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        std::fs::read_link(work.join("ln")).unwrap(),
        PathBuf::from("a.txt")
    );
}

/// A link created after the rescue where the restore writes one is not
/// replaced either (nothing was there when the rescue was taken).
#[cfg(unix)]
#[test]
fn a_link_created_after_the_rescue_where_the_restore_writes_a_link_is_not_replaced() {
    let temp = TempDir::new("s2-link-created-late");
    write(&temp, "a.txt", "saved a\n");
    let work = temp.0.join("work");
    std::os::unix::fs::symlink("a.txt", work.join("ln")).unwrap();
    assert_eq!(run(&temp.0, &["init", "--project", "resolve"]).code, 0);
    assert_eq!(
        run(
            &temp.0,
            &["save", "--root", "./work", "--store", ".checkpoints"]
        )
        .code,
        0
    );
    std::fs::remove_file(work.join("ln")).unwrap();
    let out = run_paused(&temp.0, "materialize:pre-link-publish", &LOAD_YES, || {
        std::os::unix::fs::symlink("LATE", work.join("ln")).unwrap();
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/changed-after-rescue",
        "{}",
        out.stderr
    );
    assert_eq!(
        std::fs::read_link(work.join("ln")).unwrap(),
        PathBuf::from("LATE")
    );
}

/// The final look at the tree checks links too: a link the pass wrote that
/// points somewhere else by then keeps the record. (Needs symlinks, so it runs
/// where they are allowed.)
#[cfg(unix)]
#[test]
fn a_link_retargeted_before_the_final_look_keeps_the_record() {
    let temp = project("s2-link-verify");
    let work = temp.0.join("work");
    std::os::unix::fs::symlink("a.txt", work.join("ln")).unwrap();
    assert_eq!(
        run(
            &temp.0,
            &["save", "--root", "./work", "--store", ".checkpoints"]
        )
        .code,
        0
    );
    edit_all(&temp);
    std::fs::remove_file(work.join("ln")).unwrap();
    std::os::unix::fs::symlink("old", work.join("ln")).unwrap();
    let killed = run_crash(&temp.0, "restore:deletes-done-writes-pending", &LOAD_YES);
    assert_ne!(killed.code, 0, "{}", killed.stderr);
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "restore:written-before-verify", &args, || {
        std::fs::remove_file(work.join("ln")).unwrap();
        std::os::unix::fs::symlink("somewhere-else", work.join("ln")).unwrap();
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        code_of(&out),
        "restore/outcome-unverified",
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("ln"), "{}", out.stderr);
    assert_ne!(phase(&temp), "complete");
    let again = run(&temp.0, &args);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(
        std::fs::read_link(work.join("ln")).unwrap(),
        PathBuf::from("a.txt")
    );
}
