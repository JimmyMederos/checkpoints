use std::fs;

use super::super::support::{initialize, run, run_crash, tree_bytes, TempDir};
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
    let command = advice
        .split('`')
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

    run_printed_command(&destination, command);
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
        identify < move_aside && move_aside < load && advice.contains("load verb with --yes"),
        "{advice}"
    );
    assert!(
        !advice.contains("<pre-restore head>") && !advice.contains("ckpt load"),
        "{advice}"
    );
}
