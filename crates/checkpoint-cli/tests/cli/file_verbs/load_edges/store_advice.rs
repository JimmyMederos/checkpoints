use std::fs;

use super::super::support::{
    assert_short_restore_advice, initialize, run, run_crash, tree_bytes, TempDir,
};
use super::{recover, run_printed_command};

#[test]
fn legacy_advice_uses_the_original_store_from_the_recorded_destination() {
    let temp = TempDir::new("legacy-command-store");
    let original = temp.0.join("first/store=�");
    let competing = temp.0.join("second/store=�");
    initialize(&original);
    initialize(&competing);
    let refusal_dir = temp.0.join("first/client");
    let destination = temp.0.join("second/work");
    fs::create_dir(&refusal_dir).unwrap();
    fs::create_dir(&destination).unwrap();
    let original_bytes = b"the original store's rescue";
    fs::write(destination.join("one.txt"), original_bytes).unwrap();
    // The same argument resolves to different stores from the two directories.
    let store = "../store=�/.checkpoints";
    let crashed = run_crash(
        &refusal_dir,
        "restore:mid-write",
        &[
            "load",
            "main",
            "--store",
            store,
            "--root",
            destination.to_str().unwrap(),
            "--accept-different-root",
            "--yes",
            "--confirm-unusual",
        ],
    );
    assert!(
        crashed.stdout.contains("CRASH-POINT restore:mid-write"),
        "{}{}",
        crashed.stdout,
        crashed.stderr
    );
    let control = original.join(".checkpoints/restore");
    let checkpoint_reconcile::RestoreInspection::Incomplete(mut intent) =
        checkpoint_reconcile::inspect_intent(&control).unwrap()
    else {
        panic!("the interrupted load must have an intent");
    };
    let head = intent.rescue_head.as_deref().unwrap();
    let forked = run(&competing, &["fork", "main", head, "--yes"]);
    assert_eq!(forked.code, 0, "{}{}", forked.stdout, forked.stderr);
    let competing_before = tree_bytes(&competing.join(".checkpoints"));

    intent.lineage = None;
    checkpoint_reconcile::record_intent(&control, &intent).unwrap();
    let advice = recover(&run(
        &refusal_dir,
        &[
            "load",
            "--continue",
            "--store",
            store,
            "--accept-different-root",
            "--json",
        ],
    ));
    let command = assert_short_restore_advice(&advice)
        .into_iter()
        .find(|part| part.starts_with("ckpt load pre-load-"))
        .unwrap();
    let expected_root = checkpoint_format::shell_quote(&intent.root);
    assert!(
        command.contains(&format!("--root={expected_root}")),
        "{advice}"
    );
    assert!(
        command.contains("--store='/") && !command.contains(store),
        "{advice}"
    );
    fs::rename(
        control.join("restore-intent.json"),
        control.join("restore-intent.json.kept"),
    )
    .unwrap();

    let before_preview = fs::read(destination.join("one.txt")).unwrap();
    assert!(command.ends_with(" --dry-run"), "{command}");
    run_printed_command(&destination, command);
    assert_eq!(
        fs::read(destination.join("one.txt")).unwrap(),
        before_preview
    );
    let confirmed = format!("{} --yes", command.strip_suffix(" --dry-run").unwrap());
    run_printed_command(&destination, &confirmed);
    assert_eq!(
        fs::read(destination.join("one.txt")).unwrap(),
        original_bytes
    );
    assert_eq!(
        tree_bytes(&competing.join(".checkpoints")),
        competing_before
    );
}

#[test]
fn unreadable_advice_identifies_the_rescue_before_releasing_the_record() {
    let temp = TempDir::new("unreadable-rescue-advice");
    initialize(&temp.0);
    let control = temp.0.join(".checkpoints/restore");
    fs::create_dir_all(&control).unwrap();
    fs::write(control.join("restore-intent.json"), b"{").unwrap();
    let advice = recover(&run(&temp.0, &["load", "--continue", "--json"]));
    assert_eq!(assert_short_restore_advice(&advice).len(), 1, "{advice}");
    for text in [
        "heads --store=",
        "--all",
        "pre-load-*",
        "pre-restore-*",
        "listed checkpoint serial",
    ] {
        assert!(advice.contains(text), "{text:?} missing from {advice}");
    }
    let identify = advice.find("Identify the rescue head first").unwrap();
    let move_aside = advice.find("move ").unwrap();
    let load = advice.find("using that exact head name").unwrap();
    assert!(
        identify < move_aside
            && move_aside < load
            && advice.contains("load verb and --dry-run")
            && advice.contains("A partial rescue covers only its recorded selection"),
        "{advice}"
    );
    assert!(
        !advice.contains("<pre-restore head>") && !advice.contains("ckpt load"),
        "{advice}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn legacy_advice_withholds_lossy_and_prefixed_relative_destinations() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let temp = TempDir::new("legacy-lossy-root");
    initialize(&temp.0);
    let root = temp.0.join(OsStr::from_bytes(b"work-\xff"));
    let lookalike = temp.0.join("work-�");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&lookalike).unwrap();
    fs::write(root.join("one.txt"), b"the original tree").unwrap();
    fs::write(lookalike.join("one.txt"), b"keep the lookalike").unwrap();
    let store = temp.0.join(".checkpoints");
    let control = store.join("restore");
    let out = run_crash(
        &root,
        "restore:mid-write",
        &[
            "load",
            "main",
            "--store",
            store.to_str().unwrap(),
            "--accept-different-root",
            "--yes",
            "--confirm-unusual",
        ],
    );
    assert!(
        out.stdout.contains("CRASH-POINT restore:mid-write"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    let checkpoint_reconcile::RestoreInspection::Incomplete(mut intent) =
        checkpoint_reconcile::inspect_intent(&control).unwrap()
    else {
        panic!("the interrupted load must have an intent");
    };
    assert_eq!(intent.root, lookalike.to_str().unwrap());
    intent.lineage = None;
    let work = temp.0.join("work");
    for (recorded, other) in [
        (intent.root.clone(), &lookalike),
        (format!(r"\\?\{}", work.display()), &work),
    ] {
        intent.root = recorded;
        checkpoint_reconcile::record_intent(&control, &intent).unwrap();
        let out = run(&temp.0, &["load", "--continue", "--json"]);
        let advice = recover(&out);
        assert!(
            advice.contains("verifying the original destination independently")
                && advice.contains("absolute path with --root"),
            "{advice}"
        );
        assert!(
            !out.stdout.contains(other.to_str().unwrap())
                && !advice.contains("ckpt load pre-load-"),
            "{}",
            out.stdout
        );
    }
    assert_eq!(
        fs::read(lookalike.join("one.txt")).unwrap(),
        b"keep the lookalike"
    );
}

#[test]
fn unreadable_advice_allows_retry_after_an_empty_destination() {
    let temp = TempDir::new("unreadable-empty-destination");
    initialize(&temp.0);
    let destination = temp.0.join("work");
    fs::remove_file(destination.join("one.txt")).unwrap();
    let store = temp.0.join(".checkpoints");
    let control = store.join("restore");
    let args = [
        "load",
        "main",
        "--store",
        store.to_str().unwrap(),
        "--root",
        destination.to_str().unwrap(),
        "--yes",
        "--confirm-unusual",
    ];
    let crash = run_crash(&temp.0, "restore:rescued-nothing-deleted", &args);
    assert!(
        crash
            .stdout
            .contains("CRASH-POINT restore:rescued-nothing-deleted"),
        "{}{}",
        crash.stdout,
        crash.stderr
    );
    let checkpoint_reconcile::RestoreInspection::Incomplete(intent) =
        checkpoint_reconcile::inspect_intent(&control).unwrap()
    else {
        panic!("the interrupted load must have an intent");
    };
    assert_eq!(intent.rescue_ref, checkpoint_reconcile::NOTHING_TO_RESCUE);
    let record = control.join("restore-intent.json");
    fs::write(&record, b"{").unwrap();
    let advice = recover(&run(&temp.0, &["load", "--continue", "--json"]));
    let empty_steps = advice
        .split_once("(2)")
        .unwrap()
        .1
        .split_once("(3)")
        .unwrap()
        .0;
    let (condition, _) = empty_steps.split_once("move this record aside").unwrap();
    assert!(
        condition.contains("Only if you know the destination was empty before this restore")
            && !condition.contains("listing")
            && !condition.contains("head"),
        "{empty_steps}"
    );
    for detail in [
        "keep the record",
        "A rescue head missing from the listing may have been moved or deleted",
        "Rerun the original load or restore-files verb",
        "--dry-run",
        "--yes",
        "absolute --store and --root",
    ] {
        assert!(advice.contains(detail), "{detail:?} missing from {advice}");
    }
    let kept = control.join("restore-intent.json.kept");
    fs::rename(record, &kept).unwrap();
    let retried = run(&destination, &args);
    assert_eq!(retried.code, 0, "{}{}", retried.stdout, retried.stderr);
    assert_eq!(fs::read(kept).unwrap(), b"{");
    assert_eq!(fs::read(destination.join("one.txt")).unwrap(), b"saved\n");
}

#[test]
fn a_store_without_a_pending_restore_offers_a_fresh_preview() {
    let temp = TempDir::new("restore-fresh-advice");
    initialize(&temp.0);
    let other = TempDir::new("restore-fresh-advice-other-cwd");
    let root = temp.0.join("work");
    let store = temp.0.join(".checkpoints");
    for completed in [false, true] {
        if completed {
            fs::write(root.join("one.txt"), b"edited").unwrap();
            let out = run(&temp.0, &["load", "main", "--root", "work", "--yes"]);
            assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        }
        for verb in ["load", "restore-files"] {
            let out = run(&temp.0, &[verb, "--continue", "--store", ".checkpoints"]);
            assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
            assert!(
                out.stderr.contains("restore/nothing-to-resolve"),
                "{}",
                out.stderr
            );
            let commands = assert_short_restore_advice(&out.stderr);
            let [command] = commands.as_slice() else {
                panic!("{}", out.stderr);
            };
            let store = fs::canonicalize(&store).unwrap();
            assert!(
                command.starts_with(&format!("ckpt {verb} "))
                    && command.contains(&format!(
                        "--store={}",
                        checkpoint_format::shell_quote(store.to_str().unwrap())
                    ))
                    && command.ends_with(" --dry-run"),
                "{command}"
            );
            let command = command.replace("'<checkpoint>'", "main").replace(
                "'<absolute destination>'",
                &checkpoint_format::shell_quote(root.to_str().unwrap()),
            );
            run_printed_command(&other.0, &command);
        }
    }
}
