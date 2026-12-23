use super::super::support::{run, run_bounded, run_paused};
use super::{
    code_of, edit_all, files, interrupted_load, phase, project, saved, store_bytes, write,
    LOAD_YES, RECORD,
};

/// `args` of a restore that does not wait for a save to end.
fn at_once<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let mut args = args.to_vec();
    args.splice(1..1, ["--lock-timeout", "0"]);
    args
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
                &at_once(&[
                    "restore-files",
                    "main",
                    "--root",
                    "./work",
                    "--yes",
                    "--confirm-unusual",
                ]),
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
                vec!["gc", "--yes"],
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

/// `gc` closes old safety heads. One that is being loaded is in no record yet,
/// so only the guard keeps it: without it the load wrote the files and then had
/// no head to move to.
#[test]
fn gc_does_not_close_the_head_that_a_load_has_begun_to_load() {
    let temp = project("resolve-gc-running");
    let heads = temp.0.join(".checkpoints/heads");
    let main = std::fs::read_to_string(heads.join("main.json")).unwrap();
    for n in 0..30 {
        let name = format!("pre-load-{n:04}");
        let head = checkpoint_format::parse_json(&main).unwrap();
        let mut head = head.as_object().unwrap().clone();
        head.set("name", name.as_str().into());
        head.set("rescue", checkpoint_format::JsonValue::Bool(true));
        head.set(
            "created_at",
            format!("2020-01-{:02}T00:00:00.000Z", n + 1).into(),
        );
        let bytes = checkpoint_format::canonical_bytes(&head.into()).unwrap();
        std::fs::write(heads.join(format!("{name}.json")), bytes).unwrap();
    }
    edit_all(&temp);
    let mut load = LOAD_YES;
    load[1] = "pre-load-0000";
    let out = run_paused(&temp.0, "restore:rescued-before-intent", &load, || {
        let gc = run(&temp.0, &["gc", "--yes"]);
        assert_eq!(
            code_of(&gc),
            "restore/another-restore-running",
            "{}",
            gc.stdout
        );
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(files(&temp), saved());
    let gc = run(&temp.0, &["gc", "--yes"]);
    assert_eq!(gc.code, 0, "{}{}", gc.stdout, gc.stderr);
    assert!(
        heads.join("pre-load-0000.json").exists(),
        "the current head"
    );
    assert!(!heads.join("pre-load-0001.json").exists(), "an old one");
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
            let other = run(&temp.0, &at_once(args));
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

/// A person's restore does not fail because something saves just then: it waits,
/// and says so.
#[test]
fn a_restore_waits_for_a_save_to_end() {
    let temp = project("guard-wait");
    assert_eq!(run(&temp.0, &["fork", "main", "side", "--yes"]).code, 0);
    edit_all(&temp);
    let mut load = LOAD_YES;
    load[1] = "side";
    let save = ["save", "--root", "./work", "--store", ".checkpoints"];
    let mut waiting = None;
    let out = run_paused(&temp.0, "save:walked-before-read", &save, || {
        let mut child = std::process::Command::new(super::super::support::BIN);
        child.args(load).current_dir(&temp.0);
        child.stdout(std::process::Stdio::piped());
        child.stderr(std::process::Stdio::piped());
        let mut child = child.spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1500));
        assert!(child.try_wait().unwrap().is_none(), "it did not wait");
        waiting = Some(child);
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let loaded = waiting.unwrap().wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&loaded.stderr);
    assert!(loaded.status.success(), "{said}");
    assert_eq!(said.matches("waiting for a save").count(), 1, "{said}");
    assert_eq!(files(&temp), saved());
}

/// Another restore it does not wait for.
#[test]
fn a_restore_is_refused_at_once_while_another_one_runs() {
    let temp = project("guard-no-wait");
    assert_eq!(run(&temp.0, &["fork", "main", "side", "--yes"]).code, 0);
    edit_all(&temp);
    let mut load = LOAD_YES;
    load[1] = "side";
    let mut second = None;
    let out = run_paused(&temp.0, "restore:rescued-before-intent", &load, || {
        second = Some(run(&temp.0, &load));
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let second = second.unwrap();
    assert_eq!(code_of(&second), "restore/another-restore-running");
    assert!(!second.stderr.contains("waiting"), "{}", second.stderr);
}

/// What a restore planned is not sure before it holds the guard: a `gc --yes` can
/// come between, also without a wait. It is refused then, and has changed nothing:
/// not stopped in the middle, with files deleted and none to put back. So it is when
/// the plan has no write for what is gone (`matches`: a file is edited after the
/// plan), and when only the file list is (`list`: another checkpoint has all files).
#[test]
fn a_restore_whose_source_was_collected_before_the_guard_changes_nothing() {
    let day = 86_400_000;
    let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap();
    let later = (now.as_millis() + 200 * day).to_string();
    let verbs = ["load", "take", "restore-files"];
    let cases = ["edited", "matches", "list"];
    for (verb, case) in verbs.iter().flat_map(|v| cases.map(|case| (*v, case))) {
        let temp = project(&format!("guard-collected-{verb}-{case}"));
        let ok = |args: &[&str]| {
            let out = run(&temp.0, args);
            assert_eq!(out.code, 0, "{args:?}: {}{}", out.stdout, out.stderr);
        };
        let mut load = LOAD_YES;
        load[1] = "side";
        ok(&["fork", "main", "first", "--yes"]);
        let only_here = "only here\n".repeat(200_000);
        if case == "list" {
            std::fs::remove_file(temp.0.join("work/b.txt")).unwrap();
        } else {
            write(&temp, "a.txt", &only_here);
        }
        ok(&["save", "--root", "./work", "--store", ".checkpoints"]);
        ok(&["fork", "main", "side", "--yes"]);
        ok(&["overwrite", "main", "first", "--yes"]);
        let edit = || write(&temp, "a.txt", "edited\n");
        let edit_late = || (case == "matches").then(edit);
        if case != "matches" {
            edit();
        }
        write(&temp, "extra.txt", "not saved\n");
        let head = temp.0.join(".checkpoints/heads/side.json");
        let head = checkpoint_format::parse_json(&std::fs::read_to_string(head).unwrap());
        let head = head.unwrap();
        let id = head.as_object().unwrap().get("checkpoint_id").unwrap();
        let id = id.as_str().unwrap();
        let common = ["--root", "./work", "--yes", "--confirm-unusual"];
        let forget = || {
            ok(&["delete", "side"]);
            // The head that `overwrite` kept.
            for head in std::fs::read_dir(temp.0.join(".checkpoints/heads")).unwrap() {
                let head = head.unwrap().path();
                let name = head.file_stem().unwrap().to_str().unwrap();
                if name.starts_with("pre-") {
                    ok(&["delete", name]);
                }
            }
            // Undo keeps what the last ten commands had.
            for n in 0..6 {
                ok(&["fork", "main", &format!("n{n}"), "--yes"]);
                ok(&["delete", &format!("n{n}")]);
            }
        };
        let gc = |env: &[(&str, &str)]| {
            let mut gc = std::process::Command::new(super::super::support::BIN);
            gc.args(["gc", "--yes"]).current_dir(&temp.0);
            gc.env("CHECKPOINT_RS_NOW_MS", &later);
            gc.envs(env.iter().copied());
            gc.stdout(std::process::Stdio::piped()).spawn().unwrap()
        };
        let collected = |gc: std::process::Child| {
            let out = gc.wait_with_output().unwrap();
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{said}");
            assert!(!said.contains("COLLECTED 0 object"), "{said}");
        };
        let out = if verb == "restore-files" {
            // Planned while a gc has the guard, and waits for that.
            forget();
            let (signal, release) = (temp.0.join("gc-signal"), temp.0.join("gc-release"));
            let gc = gc(&[
                ("CHECKPOINT_ALLOW_PAUSE_POINTS", "1"),
                ("CHECKPOINT_PAUSE_AT", "gc:planned-before-receipts"),
                ("CHECKPOINT_PAUSE_SIGNAL", signal.to_str().unwrap()),
                ("CHECKPOINT_PAUSE_RELEASE", release.to_str().unwrap()),
            ]);
            while !signal.exists() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let args = [&["restore-files", id], &common[..]].concat();
            std::thread::scope(|scope| {
                let restore = scope.spawn(|| run(&temp.0, &args));
                std::thread::sleep(std::time::Duration::from_millis(1000));
                edit_late();
                std::fs::write(&release, "").unwrap();
                collected(gc);
                restore.join().unwrap()
            })
        } else {
            let args = match verb {
                "load" => load.to_vec(),
                _ => [&["take", id], &common[..], &["--", "a.txt"]].concat(),
            };
            let seam = format!("{verb}:planned-before-confirm");
            run_paused(&temp.0, &seam, &args, || {
                forget();
                collected(gc(&[]));
                edit_late();
            })
        };
        let of = format!("{verb}, {case}: {}{}", out.stdout, out.stderr);
        println!("{of}");
        assert_eq!(code_of(&out), "restore/source-unreadable", "{of}");
        let tree = files(&temp);
        assert_eq!(tree["a.txt"], "edited\n", "{of}");
        let b = (case != "list").then_some("saved b.txt\n");
        assert_eq!(tree.get("b.txt").map(String::as_str), b, "{of}");
        assert_eq!(tree.len(), 4 + b.iter().len(), "{of}");
        assert!(!temp.0.join(RECORD).exists(), "{of}");
    }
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
            let other = run_bounded(&temp.0, &at_once(&LOAD_YES), 20);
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

/// R8 for every command that holds the store lock: a restore started while one
/// is working is refused, whichever command it is. (Survivors would be a verb
/// that checks the guard at entry and then lets it go.)
#[test]
fn a_restore_cannot_begin_under_any_command_that_saves_or_moves_a_head() {
    // `save` is covered by its own test; these are the head verbs, and `gc`.
    let commands: [(&str, &[&str]); 6] = [
        ("gc", &["gc", "--yes"]),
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
        let seam = match name {
            "gc" => "gc:lock-bound-before-mark",
            _ => "store:lock-held-before-work",
        };
        let out = run_paused(&temp.0, seam, args, || {
            let other = run_bounded(&temp.0, &at_once(&LOAD_YES), 20);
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
            let other = run_bounded(&temp.0, &at_once(&LOAD_YES), 20);
            refused = Some((other.code, code_of(&other)));
        },
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        refused,
        Some((1, "restore/another-restore-running".to_string()))
    );
}

// ---------------------------------------------------------------------------
// R19: the guard and the record are reached through held handles
// ---------------------------------------------------------------------------

/// `<store>/restore` is a symbolic link into another directory: `save` refuses
/// (the restore guard cannot be taken through it) and creates nothing behind
/// the link, the tree is not saved, and the target directory stays untouched.
#[cfg(unix)]
#[test]
fn a_save_refuses_a_linked_restore_directory_and_creates_nothing_behind_it() {
    let temp = project("r19-linked-control");
    let control = temp.0.join(".checkpoints/restore");
    std::fs::remove_dir_all(&control).unwrap();
    let elsewhere = temp.0.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("keep.txt"), b"precious").unwrap();
    std::os::unix::fs::symlink(&elsewhere, &control).unwrap();
    edit_all(&temp);
    let out = run(
        &temp.0,
        &["save", "--root", "./work", "--store", ".checkpoints"],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(code_of(&out), "restore/guard-unusable", "{}", out.stderr);
    let names: Vec<_> = std::fs::read_dir(&elsewhere)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from("keep.txt")]);
    assert_eq!(
        std::fs::read(elsewhere.join("keep.txt")).unwrap(),
        b"precious"
    );
    assert!(std::fs::symlink_metadata(&control)
        .unwrap()
        .file_type()
        .is_symlink());
}

/// The record a save checks is read through the `restore/` it took the guard
/// in. Paused with the guard held and the record not yet read, `restore/` is
/// moved away and a new one, holding a torn record, put at its path: the save
/// reads the record beside its lock (there is none) and saves; a read by path
/// would have found the torn record somewhere the lock is not.
#[cfg(unix)]
#[test]
fn a_save_reads_the_record_beside_the_guard_it_holds() {
    let temp = project("r19-record-beside");
    edit_all(&temp);
    let control = temp.0.join(".checkpoints/restore");
    let moved = temp.0.join(".checkpoints/restore-moved");
    let out = run_paused(
        &temp.0,
        "restore:guard-held-before-record-read",
        &["save", "--root", "./work", "--store", ".checkpoints"],
        || {
            std::fs::rename(&control, &moved).unwrap();
            std::fs::create_dir(&control).unwrap();
            std::fs::write(control.join("restore-intent.json"), b"{ torn").unwrap();
        },
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!moved.join("restore-intent.json").exists());
}

/// R19 (PR #26 review 1, item 1). A restore hands the executor the `restore/`
/// its exclusive guard was taken in, and the executor reads and writes every
/// phase of the record through it. Paused after the rescue and before the
/// record is first written, `restore/` is moved away and a symbolic link to a
/// directory outside the store is put at its path: the record is written into
/// the held directory, wherever it now is, and nothing into the directory the
/// link names. (By path, the record went through the link, outside the store.)
#[cfg(unix)]
#[test]
fn a_restore_writes_its_record_only_into_the_directory_its_guard_holds() {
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
        let temp = project("r19-executor-held");
        edit_all(&temp);
        let control = temp.0.join(".checkpoints/restore");
        let held = temp.0.join(".checkpoints/restore-held");
        let outside = temp.0.join("outside");
        std::fs::create_dir(&outside).unwrap();
        let out = run_paused(&temp.0, "restore:rescued-before-intent", running, || {
            std::fs::rename(&control, &held).unwrap();
            std::os::unix::fs::symlink(&outside, &control).unwrap();
        });
        let names: Vec<_> = std::fs::read_dir(&outside)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(names.is_empty(), "{running:?}: written outside: {names:?}");
        assert_eq!(out.code, 0, "{running:?}: {}{}", out.stdout, out.stderr);
        let record = std::fs::read_to_string(held.join("restore-intent.json")).unwrap();
        assert!(
            record.contains("\"phase\": \"complete\""),
            "{running:?}: {record}"
        );
    }
}

/// R19 (PR #26 review 2, item 4b). Admission reads the record through the
/// `restore/` the exclusive guard was taken in, too, not only the writes after
/// it. Paused with the guard held and admission not yet made, `restore/` is
/// moved away and a new one holding a torn record put at its path: the
/// restore admits on the held directory (no record there), completes its
/// record in it, and never reads or touches the torn one. (By path, admission
/// would have refused the torn record.)
#[cfg(unix)]
#[test]
fn a_restore_admits_on_the_record_in_the_directory_its_guard_holds() {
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
        let temp = project("r19-admission-held");
        edit_all(&temp);
        let control = temp.0.join(".checkpoints/restore");
        let held = temp.0.join(".checkpoints/restore-held");
        let torn = control.join("restore-intent.json");
        let out = run_paused(
            &temp.0,
            "restore:guard-held-before-admission",
            running,
            || {
                std::fs::rename(&control, &held).unwrap();
                std::fs::create_dir(&control).unwrap();
                std::fs::write(&torn, b"{ torn").unwrap();
            },
        );
        assert_eq!(out.code, 0, "{running:?}: {}{}", out.stdout, out.stderr);
        let record = std::fs::read_to_string(held.join("restore-intent.json")).unwrap();
        assert!(
            record.contains("\"phase\": \"complete\""),
            "{running:?}: {record}"
        );
        assert_eq!(std::fs::read(&torn).unwrap(), b"{ torn", "{running:?}");
    }
}

/// R19 (PR #26 review 1, item 5). `--continue` and `--abort` read the record
/// before they take any guard; that read looks it up from the store root
/// without following anything, so a `restore/` that is a link to a directory
/// holding a record is refused, never read through, and nothing is changed.
#[cfg(unix)]
#[test]
fn continue_and_abort_do_not_read_a_record_through_a_linked_restore_directory() {
    let temp = interrupted_load("r19-open-linked");
    let control = temp.0.join(".checkpoints/restore");
    let elsewhere = temp.0.join("elsewhere");
    std::fs::rename(&control, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &control).unwrap();
    let listing = || {
        let mut names: Vec<_> = std::fs::read_dir(&elsewhere)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = listing();
    let tree = files(&temp);
    for args in [
        vec!["load", "--continue", "--dry-run"],
        vec!["load", "--abort", "--dry-run"],
        vec!["load", "--continue", "--yes", "--confirm-unusual"],
    ] {
        let out = run(&temp.0, &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(
            code_of(&out),
            "restore/intent-inspect-failed",
            "{args:?}: {}",
            out.stderr
        );
        assert_eq!(files(&temp), tree, "{args:?}");
    }
    assert_eq!(listing(), before, "nothing changed behind the link");
}
