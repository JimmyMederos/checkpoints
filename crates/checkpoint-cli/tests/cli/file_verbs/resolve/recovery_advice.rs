use super::super::support::{assert_short_restore_advice, json, run, run_crash, run_paused};
use super::field;
use super::{
    assert_names_the_way_out, code_of, edit_all, files, follow_the_way_out, interrupted_load,
    interrupted_take, project, record, write,
};
use checkpoint_format::JsonValue;

#[test]
fn a_root_that_was_moved_deleted_or_recreated_has_a_named_way_out() {
    // Moved.
    let temp = interrupted_load("s3-moved");
    std::fs::rename(temp.0.join("work"), temp.0.join("work-moved")).unwrap();
    let store = temp.0.join(".checkpoints");
    let canonical_store = std::fs::canonicalize(&store).unwrap();
    let store_args = [store, canonical_store]
        .into_iter()
        .filter(|path| path.is_absolute())
        .map(|path| checkpoint_format::shell_quote(path.to_str().unwrap()))
        .collect::<Vec<_>>();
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
        let commands = assert_short_restore_advice(&out.stderr);
        let flags = args[2..].join(" ");
        assert!(
            store_args.iter().any(|store_arg| {
                let retry = format!("ckpt load {} --store={store_arg} {flags}", args[1]);
                commands.contains(&retry.as_str())
            }),
            "{}",
            out.stderr
        );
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
