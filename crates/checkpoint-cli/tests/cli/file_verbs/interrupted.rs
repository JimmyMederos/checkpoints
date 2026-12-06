//! An interrupted restore blocks the store, and says so truthfully (PR #3
//! review, F1; docs/HAZARDS.md W4). Real binary, both OSes: the interruption is
//! made with the existing crash seam, so it is the record a real stop leaves.

use super::support::{
    initialize, json, run, run_crash, run_with_env, tree_bytes, Outcome, TempDir,
};

const SAVE: [&str; 6] = ["save", "--root", "./work", "--store", ".checkpoints", "-m"];

fn save(cwd: &std::path::Path, message: &str) -> Outcome {
    let mut args: Vec<&str> = SAVE.to_vec();
    args.push(message);
    run(cwd, &args)
}

fn log_lines(cwd: &std::path::Path) -> usize {
    let out = run(cwd, &["log", "--all", "--store", ".checkpoints"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    out.stdout.lines().count()
}

const LOAD_YES: [&str; 6] = [
    "load",
    "main",
    "--root",
    "./work",
    "--yes",
    "--confirm-unusual",
];

/// A project whose restore was interrupted after the rescue and before the
/// first delete: the record a crash, a read-only file or a held-open file
/// leaves.
fn interrupted_project(tag: &str) -> TempDir {
    let temp = TempDir::new(tag);
    initialize(&temp.0);
    std::fs::write(temp.0.join("work/one.txt"), b"changed since the save\n").unwrap();
    let crashed = run_crash(&temp.0, "restore:rescued-nothing-deleted", &LOAD_YES);
    assert_ne!(crashed.code, 0, "{}", crashed.stderr);
    assert!(temp
        .0
        .join(".checkpoints/restore/restore-intent.json")
        .exists());
    temp
}

/// `ckpt save` used to record the half-restored tree on the old head without a
/// word. It now refuses before capturing anything, says what is half done, names
/// the rescue head and the manual steps, and writes no checkpoint.
#[test]
fn save_refuses_while_a_restore_is_interrupted_and_writes_nothing() {
    let temp = interrupted_project("interrupted-save");
    let before_log = log_lines(&temp.0);
    let before_tree = tree_bytes(&temp.0.join("work"));

    let out = save(&temp.0, "mixed");
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("save/interrupted-restore-present"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("pre-load-"),
        "names the rescue head: {}",
        out.stderr
    );
    assert!(
        out.stderr.contains("ckpt load --continue") && out.stderr.contains("ckpt load --abort"),
        "names the commands that resolve it: {}",
        out.stderr
    );
    assert!(!out.stderr.contains("re-run with resume"), "{}", out.stderr);
    assert_eq!(log_lines(&temp.0), before_log, "save wrote a checkpoint");
    assert_eq!(tree_bytes(&temp.0.join("work")), before_tree);

    // The same facts for a script.
    let mut args: Vec<&str> = SAVE.to_vec();
    args.push("mixed");
    args.push("--json");
    let machine = run(&temp.0, &args);
    assert_eq!(machine.code, 1, "{}", machine.stderr);
    let text = format!("{:?}", json(&machine));
    assert!(text.contains("save/interrupted-restore-present"), "{text}");
    assert!(text.contains("rescue_head"), "{text}");

    // The manual steps the refusal names work: delete the record, and save is
    // allowed again.
    std::fs::remove_file(temp.0.join(".checkpoints/restore/restore-intent.json")).unwrap();
    let after = save(&temp.0, "after the intent was dealt with");
    assert_eq!(after.code, 0, "{}{}", after.stdout, after.stderr);
}

/// The hint on the restore verbs named a flag that does not exist
/// ("re-run with resume"). It now says what is half done and the steps that
/// work today, and the steps are true: with the record deleted the restore
/// runs again (saving the tree as it is on a new rescue head first).
#[test]
fn the_restore_refusal_tells_the_truth_and_its_steps_work() {
    let temp = interrupted_project("interrupted-hint");
    let before = tree_bytes(&temp.0.join("work"));

    for args in [
        LOAD_YES.to_vec(),
        vec!["load", "main", "--root", "./work", "--dry-run"],
        vec!["restore-files", "main", "--root", "./work", "--dry-run"],
        vec![
            "restore-files",
            "main",
            "--root",
            "./work",
            "--yes",
            "--confirm-unusual",
        ],
        vec!["take", "main", "--root", "./work", "--yes", "--", "one.txt"],
    ] {
        let out = run(&temp.0, &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("restore/incomplete-restore-present"),
            "{args:?}: {}",
            out.stderr
        );
        assert!(
            !out.stderr.contains("re-run with resume"),
            "{args:?}: {}",
            out.stderr
        );
        assert!(
            out.stderr.contains("ckpt load --continue") && out.stderr.contains("ckpt load --abort"),
            "{args:?}: {}",
            out.stderr
        );
        assert!(out.stderr.contains("pre-load-"), "{args:?}: {}", out.stderr);
        // The warning that makes the order of the steps matter: saving before
        // the record is deleted would record a half-switched tree (PR #3
        // review 2, item 6: this sentence could be dropped unnoticed).
        assert!(
            out.stderr
                .contains("Do not save there until one has finished"),
            "{args:?}: {}",
            out.stderr
        );
        assert_eq!(tree_bytes(&temp.0.join("work")), before, "{args:?}");
    }

    std::fs::remove_file(temp.0.join(".checkpoints/restore/restore-intent.json")).unwrap();
    let again = run(&temp.0, &LOAD_YES);
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(
        std::fs::read(temp.0.join("work/one.txt")).unwrap(),
        b"saved\n"
    );
}

/// A restore record that exists but cannot be read may be the only evidence of
/// an interrupted restore. A fresh restore used to run straight over it (the
/// reader says "unreadable blocks too"; admission let it through) and `save`
/// ignored it. Now both refuse, naming the file, and change nothing.
#[test]
fn an_unreadable_restore_record_blocks_restore_and_save_alike() {
    let temp = TempDir::new("interrupted-unreadable");
    initialize(&temp.0);
    std::fs::write(temp.0.join("work/one.txt"), b"changed since the save\n").unwrap();
    std::fs::create_dir_all(temp.0.join(".checkpoints/restore")).unwrap();
    let record = temp.0.join(".checkpoints/restore/restore-intent.json");
    std::fs::write(&record, b"{\"phase\":").unwrap();
    let before = tree_bytes(&temp.0.join("work"));
    let before_log = log_lines(&temp.0);

    for args in [
        LOAD_YES.to_vec(),
        vec![
            "restore-files",
            "main",
            "--root",
            "./work",
            "--yes",
            "--confirm-unusual",
        ],
        vec!["take", "main", "--root", "./work", "--yes", "--", "one.txt"],
    ] {
        let out = run(&temp.0, &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("restore/intent-unreadable"),
            "{args:?}: {}",
            out.stderr
        );
        assert!(
            out.stderr.contains("restore-intent.json"),
            "{args:?}: {}",
            out.stderr
        );
        assert_eq!(tree_bytes(&temp.0.join("work")), before, "{args:?}");
    }
    let out = save(&temp.0, "over unreadable evidence");
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("save/interrupted-restore-present"),
        "{}",
        out.stderr
    );
    assert_eq!(log_lines(&temp.0), before_log);
    // The record itself is untouched: the evidence is kept.
    assert_eq!(std::fs::read(&record).unwrap(), b"{\"phase\":");
}

/// A restore into a scratch directory, killed part way.
fn interrupted_scratch(tag: &str) -> TempDir {
    interrupted_into(tag, "scratch")
}

/// A restore into `rel` (under the temp dir), killed part way.
fn interrupted_into(tag: &str, rel: &str) -> TempDir {
    let temp = TempDir::new(tag);
    initialize(&temp.0);
    std::fs::create_dir_all(temp.0.join(rel)).unwrap();
    std::fs::write(
        temp.0.join(rel).join("stray.txt"),
        b"not in the checkpoint\n",
    )
    .unwrap();
    let root = format!("./{rel}");
    let killed = run_crash(
        &temp.0,
        "restore:mid-write",
        &[
            "restore-files",
            "main",
            "--root",
            &root,
            "--accept-different-root",
            "--confirm-unusual",
            "--yes",
        ],
    );
    assert_ne!(killed.code, 0, "{}", killed.stderr);
    assert!(temp
        .0
        .join(".checkpoints/restore/restore-intent.json")
        .exists());
    temp
}

/// HAZARDS H135 (review): the restored directory's ancestors were walked by
/// NAME. Move an ancestor of it into the project and leave a symlink at the
/// old path: the recorded path still opens the same directory (its identity
/// matches), but its lexical ancestors never include the project, so a save
/// of the project was allowed and recorded the half-restored mixture.
#[cfg(unix)]
#[test]
fn a_save_around_a_restored_directory_reached_through_a_symlink_is_refused() {
    let temp = interrupted_into("interrupted-moved-ancestor", "a/scratch");
    std::fs::rename(temp.0.join("a"), temp.0.join("work/a")).unwrap();
    std::os::unix::fs::symlink(temp.0.join("work/a"), temp.0.join("a")).unwrap();
    assert!(temp.0.join("a/scratch").is_dir());
    let before_log = log_lines(&temp.0);
    let out = save(&temp.0, "would hold the half-restored tree");
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("save/interrupted-restore-present"),
        "{}",
        out.stderr
    );
    assert_eq!(log_lines(&temp.0), before_log, "no checkpoint was written");
}

/// HAZARDS H135: one killed restore into ANY directory froze every save in
/// the store. The record blocks a save only for what it protects: the
/// half-restored directory (a save of it, inside it, or around it would
/// record the mixture) and the heads the resolution relies on. The project
/// beside it saves.
#[test]
fn a_save_beside_an_interrupted_restore_is_not_blocked_but_one_over_it_is() {
    let temp = interrupted_scratch("interrupted-beside");
    std::fs::write(temp.0.join("work/one.txt"), b"edited in the project\n").unwrap();
    let before_log = log_lines(&temp.0);
    let out = save(&temp.0, "the project, beside the restore");
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(log_lines(&temp.0), before_log + 1);

    let before_log = log_lines(&temp.0);
    for root in ["./scratch", "."] {
        let out = run(
            &temp.0,
            &["save", "--root", root, "--store", ".checkpoints", "-m", "x"],
        );
        assert_eq!(out.code, 1, "{root}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("save/interrupted-restore-present"),
            "{root}: {}",
            out.stderr
        );
    }
    assert_eq!(log_lines(&temp.0), before_log, "no checkpoint was written");
}

/// HAZARDS H135: the refusal was one ~400-word line, and with no ref typed it
/// spelled the by-hand command `ckpt restore-files ""`. It is a few short
/// lines that name `--continue` and `--abort` first.
#[test]
fn the_interrupted_restore_refusal_is_short_and_names_the_way_out() {
    let temp = interrupted_scratch("interrupted-words");
    let out = run(
        &temp.0,
        &["save", "--root", "./scratch", "--store", ".checkpoints"],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let text = &out.stderr;
    assert!(text.contains("ckpt restore-files --continue"), "{text}");
    assert!(text.contains("ckpt restore-files --abort"), "{text}");
    assert!(text.contains("pre-restore-"), "{text}");
    assert!(!text.contains("\"\""), "an empty ref: {text}");
    assert!(text.lines().count() >= 4, "multi-line: {text}");
    let recovery_commands = super::support::assert_short_restore_advice(text)
        .iter()
        .filter(|command| command.contains(" --continue ") || command.contains(" --abort "))
        .count();
    assert_eq!(recovery_commands, 4, "{text}");
}

/// `--continue` refusing a different root named the API field
/// (`accept_different_root`), and the unusual-delete-set refusal never named
/// `--confirm-unusual`. Both name the flag the person types.
#[test]
fn the_override_refusals_name_the_flags() {
    let temp = interrupted_scratch("interrupted-flags");
    let out = run(&temp.0, &["restore-files", "--continue", "--dry-run"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("files/root-mismatch"), "{}", out.stderr);
    assert!(
        out.stderr.contains("--accept-different-root"),
        "{}",
        out.stderr
    );

    let fresh = TempDir::new("unusual-flag");
    initialize(&fresh.0);
    std::fs::create_dir_all(fresh.0.join("scratch")).unwrap();
    std::fs::write(fresh.0.join("scratch/stray.txt"), b"x\n").unwrap();
    let out = run(
        &fresh.0,
        &[
            "restore-files",
            "main",
            "--root",
            "./scratch",
            "--accept-different-root",
            "--yes",
        ],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("restore/unusual-delete-set"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("--confirm-unusual"), "{}", out.stderr);
}

fn pad_intent_over_budget(path: &std::path::Path) {
    use std::io::Write;

    const LIMIT: u64 = 64 * 1024 * 1024;
    let current = std::fs::metadata(path).unwrap().len();
    assert!(current <= LIMIT);
    let mut remaining = (LIMIT - current + 1) as usize;
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    let chunk = vec![b' '; 1024 * 1024];
    while remaining > 0 {
        let take = remaining.min(chunk.len());
        file.write_all(&chunk[..take]).unwrap();
        remaining -= take;
    }
    file.flush().unwrap();
    assert_eq!(std::fs::metadata(path).unwrap().len(), LIMIT + 1);
}

/// Issue #60: an existing `restore-intent.json` larger than the 64 MiB read
/// budget used to fail every command with a bare `restore/intent-inspect-failed`
/// and no recovery advice, while ignoring `CHECKPOINT_RS_BUDGET_OVERRIDES`.
/// Now it maps to `Unreadable` with the move-aside advice (and the override
/// hint), and raising `restore-intent` lets the oversized record be read.
#[test]
fn an_oversized_restore_record_shows_move_aside_advice_and_reads_with_budget_override() {
    let override_env = [("CHECKPOINT_RS_BUDGET_OVERRIDES", "restore-intent=128MiB")];

    // 1. Oversized incomplete intent (crashed at restore:rescued-nothing-deleted).
    {
        let temp = interrupted_project("oversized-incomplete");
        let record = temp.0.join(".checkpoints/restore/restore-intent.json");
        pad_intent_over_budget(&record);

        let save_out = save(&temp.0, "blocked by oversized intent");
        assert_eq!(save_out.code, 1, "{}{}", save_out.stdout, save_out.stderr);
        assert!(
            save_out.stderr.contains("save/interrupted-restore-present"),
            "{}",
            save_out.stderr
        );
        assert!(
            !save_out.stderr.contains("restore/intent-inspect-failed"),
            "{}",
            save_out.stderr
        );
        assert!(
            save_out.stderr.contains("move this record aside"),
            "{}",
            save_out.stderr
        );
        assert!(
            save_out.stderr.contains("restore-intent.json"),
            "{}",
            save_out.stderr
        );
        assert!(
            save_out.stderr.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"),
            "{}",
            save_out.stderr
        );

        for args in [
            vec!["load", "main", "--root", "./work", "--dry-run"],
            vec!["load", "--continue", "--dry-run"],
            vec!["load", "--abort", "--dry-run"],
        ] {
            let out = run(&temp.0, &args);
            assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
            assert!(
                out.stderr.contains("restore/intent-unreadable"),
                "{args:?}: {}",
                out.stderr
            );
            assert!(
                out.stderr.contains("move this record aside"),
                "{args:?}: {}",
                out.stderr
            );
            assert!(
                out.stderr.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"),
                "{args:?}: {}",
                out.stderr
            );
        }

        // JSON envelope shape stays `restore/intent-unreadable` with `details.recover`.
        let machine = run(&temp.0, &["load", "--continue", "--dry-run", "--json"]);
        assert_eq!(machine.code, 1, "{}", machine.stderr);
        let doc = json(&machine);
        let obj = doc.as_object().expect("json refusal envelope");
        assert_eq!(
            obj.get("code").and_then(|v| v.as_str()),
            Some("restore/intent-unreadable")
        );
        let recover = obj
            .get("details")
            .and_then(|v| v.as_object())
            .and_then(|d| d.get("recover"))
            .and_then(|v| v.as_str())
            .expect("details.recover");
        assert!(recover.contains("move this record aside"), "{recover}");
        assert!(recover.contains("restore-intent.json"), "{recover}");

        // Raising the `restore-intent` budget via env lets the record be read.
        for args in [
            vec!["load", "--continue", "--dry-run"],
            vec!["load", "--abort", "--dry-run"],
        ] {
            let out = run_with_env(&temp.0, &args, &override_env);
            assert_eq!(out.code, 0, "{args:?}: {}{}", out.stdout, out.stderr);
        }
        let mut save_args = SAVE.to_vec();
        save_args.push("still blocked as incomplete");
        let save_with_env = run_with_env(&temp.0, &save_args, &override_env);
        assert_eq!(
            save_with_env.code, 1,
            "{}{}",
            save_with_env.stdout, save_with_env.stderr
        );
        assert!(
            save_with_env
                .stderr
                .contains("save/interrupted-restore-present"),
            "{}",
            save_with_env.stderr
        );
        assert!(
            save_with_env.stderr.contains("ckpt load --continue"),
            "with override, save reads the real interrupted record: {}",
            save_with_env.stderr
        );
    }

    // 2. Oversized Complete record: blocked under default budget, readable
    // (and unblocks `save`) when `CHECKPOINT_RS_BUDGET_OVERRIDES` raises it.
    {
        let temp = TempDir::new("oversized-complete");
        initialize(&temp.0);
        std::fs::write(temp.0.join("work/one.txt"), b"changed before load\n").unwrap();
        let loaded = run(&temp.0, &LOAD_YES);
        assert_eq!(loaded.code, 0, "{}{}", loaded.stdout, loaded.stderr);
        let record = temp.0.join(".checkpoints/restore/restore-intent.json");
        assert!(record.exists());
        pad_intent_over_budget(&record);

        std::fs::write(temp.0.join("work/one.txt"), b"new work after complete\n").unwrap();
        let blocked = save(&temp.0, "blocked without override");
        assert_eq!(blocked.code, 1, "{}{}", blocked.stdout, blocked.stderr);
        assert!(
            blocked.stderr.contains("move this record aside"),
            "{}",
            blocked.stderr
        );

        let mut save_args = SAVE.to_vec();
        save_args.push("allowed with override");
        let unblocked = run_with_env(&temp.0, &save_args, &override_env);
        assert_eq!(
            unblocked.code, 0,
            "{}{}",
            unblocked.stdout, unblocked.stderr
        );
    }
}
