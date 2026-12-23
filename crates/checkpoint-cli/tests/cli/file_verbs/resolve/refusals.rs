use super::super::support::{run, run_crash, tree_bytes, TempDir};
use super::field;
use super::{
    assert_nothing_changed, code_of, edit_all, edited, files, interrupted_load, interrupted_take,
    lineage_str, project, record, record_file_of, store_bytes, LOAD_YES, RECORD,
};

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
            out.stderr.contains("(3) rename")
                && out.stderr.contains("(4) BEWARE")
                && out.stderr.contains("(5) Rerun")
                && out.stderr.contains("Do not save until step 4 is complete")
                && !out.stderr.contains("1. rename")
                && !out.stderr.contains("2. BEWARE"),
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
    let store = temp.0.join(".checkpoints");
    let manifest = checkpoint_history::StoreReader::new(&store)
        .blobs
        .read_bytes(&checkpoint_format::ContentHash::new(hash).unwrap())
        .unwrap();
    assert_eq!(checkpoint_testdir::remove_stored(&store, &manifest), 1);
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
