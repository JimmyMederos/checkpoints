//! Verb crash-seam kill proofs (harness = false: this
//! binary is also the crash child). Same protocol as `crash_seams.rs`:
//! arming needs BOTH `CHECKPOINT_ALLOW_CRASH_POINTS=1` and
//! `CHECKPOINT_CRASH_AT=<name>`; the seam announces synchronously on stdout
//! and aborts without destructors. Each case spawns THIS executable as the
//! probe against a disposable store, lets the named verb-scoped seam kill
//! it, then asserts post-mortem invariants by INDEPENDENTLY REOPENING the
//! wreckage through read-side readers only.
//!
//! Post-mortem laws pinned here (one proof per declared name):
//! - every head file on disk after ANY death parses COMPLETE (all pinned
//!   fields present) or does not exist at all;
//! - the journal is either ABSENT OF THE ENTRY (no row for the verb that
//!   died) or COMPLETE — never torn into an unreadable state by these verbs;
//! - the two-effect windows leave exactly the prefix effect: the rescue
//!   window leaves the rescue NAMED and the head UNMOVED (the safe
//!   direction); the moved windows leave the move DONE and discoverable
//!   even though undo cannot see it yet.
//!
//! The verb-owned seam names are declared in
//! `checkpoint_store::VERB_CRASH_POINTS` and registered in
//! `checkpoint_store::seam::CRASH_POINTS`; the final case cross-checks this
//! suite's coverage against that list and proves the unarmed production law
//! over every name.

use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_format::{parse_json, JsonObject, JsonValue};
use checkpoint_history::heads::HeadStoreReader;
use checkpoint_history::journal::JournalReader;
use checkpoint_store::{
    checkpoint, checkpoint_if_changed, fork, init_store, overwrite_head, CheckpointArgs,
    CreateOptions, ForkArgs, HeadStore, MoveOptions, OverwriteArgs, Publisher, VERB_CRASH_POINTS,
};

const FIXED_MS: u64 = 1_787_000_000_000;

fn payload(tag: &str) -> JsonValue {
    use checkpoint_format::{JsonObject, JsonValue};
    JsonValue::Object(JsonObject::from([(
        "entries",
        JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(format!("{tag}.txt"))),
            ("kind", JsonValue::from("link")),
            ("target", JsonValue::from("to")),
        ]))]),
    )]))
}

fn save(store_root: &Path, tag: &str, ts: &str) {
    let publisher = Publisher::open(store_root).unwrap();
    checkpoint(
        &publisher,
        "proj",
        "root",
        || FIXED_MS,
        &CheckpointArgs::new(vec![("files".to_string(), payload(tag))], ts),
    )
    .unwrap();
}

/// Two chained saves on `main` (A → B), then a manual rewind onto A: the
/// shape whose next save displaces B and mints a rescue.
fn rewind_setup(root: &Path) {
    init_store(root, "proj", "root", || FIXED_MS).unwrap();
    save(root, "a", "t1");
    save(root, "b", "t2");
    let records = checkpoint_history::records::RecordStoreReader::new(root.join("records"));
    // Tip after save 2 is whichever record `main` points at now.
    let heads = HeadStoreReader::new(root.join("heads"), root.join("current-head.json"));
    let main = heads.read("main").unwrap();
    let tip_b = main
        .as_object()
        .unwrap()
        .get("checkpoint_id")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    let mut older = String::new();
    for id in records.list_ids().unwrap() {
        if id != tip_b {
            older = id;
        }
    }
    assert!(
        !older.is_empty(),
        "rewind setup must find the parent record"
    );
    let publisher = Publisher::open(root).unwrap();
    let heads_write = HeadStore::new(&publisher).with_now_epoch_ms(|| FIXED_MS);
    heads_write
        .move_head(
            "main",
            &older,
            &MoveOptions {
                reason: "manual-rewind",
            },
        )
        .unwrap();
    drop(publisher);
}

/// The crash child: build the scenario DISARMED, then re-arm exactly what
/// the spawner passed and run ONE verb. Setup operations fire their own seam
/// names only, and while disarmed nothing fires at all — each death isolates
/// precisely one verb window.
fn verbs_probe(scenario: &str, root: &Path) {
    // Capture the spawner's arming EXACTLY: an armed name without the allow
    // flag must stay inert through the verb too (the production gate law).
    let allowed = std::env::var("CHECKPOINT_ALLOW_CRASH_POINTS").ok();
    let target = std::env::var("CHECKPOINT_CRASH_AT").ok();
    std::env::remove_var("CHECKPOINT_ALLOW_CRASH_POINTS");
    std::env::remove_var("CHECKPOINT_CRASH_AT");

    match scenario {
        "rewound-rescue" | "save-head-moved" => rewind_setup(root),
        "save-first" => {
            init_store(root, "proj", "root", || FIXED_MS).unwrap();
        }
        "fork-current" | "fork-journal" => {
            init_store(root, "proj", "root", || FIXED_MS).unwrap();
            save(root, "a", "t1");
        }
        "delete-removed" => {
            init_store(root, "proj", "root", || FIXED_MS).unwrap();
            save(root, "a", "t1");
            let publisher = Publisher::open(root).unwrap();
            let heads = HeadStore::new(&publisher).with_now_epoch_ms(|| FIXED_MS);
            let records = checkpoint_history::records::RecordStoreReader::new(root.join("records"));
            let tip = records.list_ids().unwrap().remove(0);
            heads
                .create("extra", &tip, &CreateOptions::default())
                .unwrap();
        }
        "overwrite-rescue" | "overwrite-moved" => {
            init_store(root, "proj", "root", || FIXED_MS).unwrap();
            save(root, "a", "t1");
            save(root, "b", "t2");
        }
        other => panic!("unknown scenario {other}"),
    }

    if allowed.as_deref() == Some("1") {
        std::env::set_var("CHECKPOINT_ALLOW_CRASH_POINTS", "1");
    }
    if let Some(target) = target {
        std::env::set_var("CHECKPOINT_CRASH_AT", target);
    }

    match scenario {
        "rewound-rescue" | "save-head-moved" => save(root, "c", "t3"),
        "save-first" => save(root, "a", "t1"),
        "fork-current" | "fork-journal" => {
            let publisher = Publisher::open(root).unwrap();
            let records = checkpoint_history::records::RecordStoreReader::new(root.join("records"));
            let a = records.list_ids().unwrap().remove(0);
            fork(
                &publisher,
                || FIXED_MS,
                &ForkArgs {
                    at_record: &a,
                    new_name: Some("side"),
                    set_current: true,
                    confirm: true,
                    rescue: false,
                },
            )
            .unwrap();
        }
        "delete-removed" => {
            let publisher = Publisher::open(root).unwrap();
            checkpoint_store::delete_head(&publisher, || FIXED_MS, "extra", false).unwrap();
        }

        _ => {
            let publisher = Publisher::open(root).unwrap();
            let records = checkpoint_history::records::RecordStoreReader::new(root.join("records"));
            let mut ids = records.list_ids().unwrap();
            let heads_r = checkpoint_history::heads::HeadStoreReader::new(
                root.join("heads"),
                root.join("current-head.json"),
            );
            let main_tip = heads_r
                .read("main")
                .unwrap()
                .as_object()
                .unwrap()
                .get("checkpoint_id")
                .and_then(JsonValue::as_str)
                .unwrap()
                .to_string();
            let index = ids
                .iter()
                .position(|id| *id != main_tip)
                .expect("a second record");
            let target_record = ids.remove(index);
            overwrite_head(
                &publisher,
                || FIXED_MS,
                &OverwriteArgs::new("main", &target_record, true),
            )
            .unwrap();
        }
    }
    // Unarmed path falls out here with the verb fully applied.
}

// ---------------------------------------------------------------------------
// Post-mortem inspection (read-side only)
// ---------------------------------------------------------------------------

fn head_json(root: &Path, name: &str) -> Option<JsonObject> {
    let encoded = checkpoint_format::heads::head_filename(name).ok()?;
    let bytes = std::fs::read(root.join("heads").join(encoded)).ok()?;
    let value = parse_json(std::str::from_utf8(&bytes).ok()?).ok()?;
    value.as_object().cloned()
}

/// Every surviving head file parses COMPLETE: all pinned fields present.
fn assert_all_heads_complete(root: &Path, seam: &str) {
    let entries = std::fs::read_dir(root.join("heads"))
        .expect("heads dir")
        .flatten();
    for entry in entries {
        let name = entry.file_name().into_string().unwrap();
        let bytes = std::fs::read(entry.path()).unwrap();
        let value = parse_json(std::str::from_utf8(&bytes).unwrap())
            .unwrap_or_else(|e| panic!("{seam}: torn head file {name}: {e}"));
        let object = value
            .as_object()
            .unwrap_or_else(|| panic!("{seam}: non-object head {name}"));
        for field in [
            "name",
            "checkpoint_id",
            "promoted",
            "created_at",
            "updated_at",
        ] {
            assert!(
                object.contains_key(field),
                "{seam}: head {name} incomplete, missing {field}"
            );
        }
    }
}

/// The journal is entirely PARSEABLE (never torn by a verb death), contains
/// exactly the SETUP rows that legitimately preceded the probe, and NO row
/// for the verb that died mid-window.
fn assert_journal_after_death(root: &Path, killed_command: &str, setup: &[&str], seam: &str) {
    let scan = JournalReader::new(root)
        .scan()
        .unwrap_or_else(|e| panic!("{seam}: journal unparseable after death: {e}"));
    assert!(scan.torn.is_none(), "{seam}: torn tail after death");
    let commands: Vec<Option<&str>> = scan
        .rows
        .iter()
        .map(|row| {
            row.as_object()
                .and_then(|object| object.get("command"))
                .and_then(JsonValue::as_str)
        })
        .collect();
    let mut expected: Vec<Option<&str>> = setup.iter().map(|command| Some(*command)).collect();
    assert_ne!(
        commands,
        {
            expected.push(Some(killed_command));
            expected.clone()
        },
        "{seam}: the killed verb must have no journal entry"
    );
    expected.pop();
    assert_eq!(
        commands, expected,
        "{seam}: only the setup rows may be present"
    );
}

fn current_head_name(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join("current-head.json")).ok()?;
    let value = parse_json(&text).ok()?;
    value.as_object()?.get("name")?.as_str().map(str::to_string)
}

// ---------------------------------------------------------------------------
// Kill proofs
// ---------------------------------------------------------------------------

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-store-crash-verbs-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        TempRoot(path.join("store"))
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(self.0.parent().unwrap());
    }
}

fn run_probe(
    root: &Path,
    scenario: &str,
    envs: &[(&str, &str)],
) -> (std::process::ExitStatus, String) {
    let exe = std::env::current_exe().expect("current test executable");
    let output = Command::new(exe)
        .arg("--verbs-probe")
        .arg(scenario)
        .arg(root)
        .envs(envs.to_vec())
        .output()
        .expect("spawn probe");
    (
        output.status,
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

/// Executed-coverage registry: names enter ONLY here, at the point where
/// this suite has asserted the child's death AND the announcement.
fn assert_killed_at(
    seam: &str,
    #[cfg_attr(windows, allow(unused_variables))] // signal evidence is unix-only (review F6)
    status: std::process::ExitStatus,
    stdout: &str,
) {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            status.signal(),
            Some(9), // SIGKILL — real process death, no unwinding
            "probe must die by SIGKILL at {seam}, got {status}"
        );
    }
    assert_eq!(stdout.trim(), format!("CRASH-POINT {seam}"));
    PROVEN.lock().unwrap().push(seam.to_string());
}

static PROVEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// rewound-save:rescue-created-head-unmoved — the rescue is NAMED at the
/// displaced tip and the save is simply not taken: head unmoved, journal
/// unwritten, but the third record DID land.
fn seam_rewound_rescue() -> Result<(), String> {
    let seam = "rewound-save:rescue-created-head-unmoved";
    let root = TempRoot::new("rewound-rescue");
    let (status, stdout) = run_probe(
        &root.0,
        "rewound-rescue",
        &[
            ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
            ("CHECKPOINT_CRASH_AT", seam),
        ],
    );
    assert_killed_at(seam, status, &stdout);

    assert_all_heads_complete(&root.0, seam);
    let rescue = head_json(&root.0, "pre-main-0817").expect("rescue head must be NAMED");
    let main = head_json(&root.0, "main").expect("main survives");
    // Rescue sits at the DISPLACED tip; main did NOT move off the rewound A.
    let displaced = rescue.get("checkpoint_id").cloned().unwrap();
    assert!(rescue.contains_key("created_at"));
    assert_ne!(
        main.get("checkpoint_id"),
        Some(&displaced),
        "head must be unmoved"
    );
    assert_eq!(rescue.get("forked_from"), Some(&JsonValue::from("main")));

    assert_journal_after_death(&root.0, "checkpoint", &["checkpoint", "checkpoint"], seam);

    // Exactly one rescue head exists.
    let count = std::fs::read_dir(root.0.join("heads"))
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .into_string()
                .unwrap()
                .starts_with("pre-main-")
        })
        .count();
    assert_eq!(count, 1);
    Ok(())
}

fn seam_first_save_current_unwritten() -> Result<(), String> {
    let seam = "save:head-moved-current-unwritten";
    let root = TempRoot::new("save-first-current");
    let (status, stdout) = run_probe(
        &root.0,
        "save-first",
        &[
            ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
            ("CHECKPOINT_CRASH_AT", seam),
        ],
    );
    assert_killed_at(seam, status, &stdout);

    let publisher = Publisher::open(&root.0).unwrap();
    let heads = HeadStore::new(&publisher);
    assert!(head_json(&root.0, "main").is_some());
    assert_eq!(heads.current().unwrap(), None);
    assert_journal_after_death(&root.0, "checkpoint", &[], seam);

    let save = || {
        let mut args = CheckpointArgs::new(vec![("files".to_string(), payload("a"))], "t2");
        args.head = Some("main");
        checkpoint_if_changed(&publisher, "proj", "root", || FIXED_MS, &args)
    };
    let current = root.0.join("current-head.json");
    let intent = root.0.join("journal-pending/main.json");
    let pending = std::fs::read(&intent).unwrap();
    for (value, code) in [
        (r#"{}"#, "head/bad-shape"),
        (r#"{"name":"other"}"#, "head/moved"),
    ] {
        std::fs::write(&current, value).unwrap();
        let error = save().expect_err("recovery must refuse an unexpected current head");
        assert_eq!(error.code, code);
        assert_eq!(std::fs::read_to_string(&current).unwrap(), value);
        assert_eq!(std::fs::read(&intent).unwrap(), pending);
        assert_journal_after_death(&root.0, "checkpoint", &[], seam);
    }
    std::fs::remove_file(current).unwrap();
    let retry = save().unwrap();
    assert!(retry.unchanged);
    assert_eq!(heads.current().unwrap().as_deref(), Some("main"));
    let scan = JournalReader::new(&root.0).scan().unwrap();
    assert_eq!(scan.rows.len(), 1);
    let forward = scan.rows[0]
        .as_object()
        .unwrap()
        .get("forward")
        .unwrap()
        .as_object()
        .unwrap();
    assert_eq!(
        forward.get("current").and_then(JsonValue::as_str),
        Some("main")
    );
    Ok(())
}

/// save:head-moved-journal-unwritten — the whole act landed EXCEPT the
/// journal: head on the fresh record, rescue intact, undo blind to it.
fn seam_save_head_moved() -> Result<(), String> {
    let seam = "save:head-moved-journal-unwritten";
    let root = TempRoot::new("save-head-moved");
    let (status, stdout) = run_probe(
        &root.0,
        "save-head-moved",
        &[
            ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
            ("CHECKPOINT_CRASH_AT", seam),
        ],
    );
    assert_killed_at(seam, status, &stdout);

    assert_all_heads_complete(&root.0, seam);
    let rescue = head_json(&root.0, "pre-main-0817").expect("rescue named");
    let main = head_json(&root.0, "main").expect("main present");
    // The rescue sits at the DISPLACED tip; the head moved onto a FRESH
    // record whose parent chain starts at the rewound tip — so the move
    // started from the rewound position, not from the displaced tip.
    let displaced = rescue.get("checkpoint_id").cloned().unwrap();
    assert_ne!(
        main.get("checkpoint_id"),
        Some(&displaced),
        "main left the displaced tip"
    );
    assert_ne!(
        main.get("previous_checkpoint_id"),
        Some(&displaced),
        "the move started from the REWOUND tip, not the displaced one"
    );
    assert!(
        main.contains_key("last_move_reason"),
        "a completed move stamps its reason"
    );

    assert_journal_after_death(&root.0, "checkpoint", &["checkpoint", "checkpoint"], seam);
    Ok(())
}

/// fork:head-created-current-unmoved — the fork exists, `current` still
/// names the OLD head (with set_current this window is real).
fn seam_fork_current_unmoved() -> Result<(), String> {
    let seam = "fork:head-created-current-unmoved";
    let root = TempRoot::new("fork-current");
    let (status, stdout) = run_probe(
        &root.0,
        "fork-current",
        &[
            ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
            ("CHECKPOINT_CRASH_AT", seam),
        ],
    );
    assert_killed_at(seam, status, &stdout);

    assert_all_heads_complete(&root.0, seam);
    let side = head_json(&root.0, "side").expect("fork head complete");
    assert!(side.contains_key("checkpoint_id"));
    assert_eq!(
        current_head_name(&root.0).as_deref(),
        Some("main"),
        "current must be unmoved at this seam"
    );
    assert_journal_after_death(&root.0, "fork", &["checkpoint"], seam);
    Ok(())
}

/// fork:head-created-journal-unwritten — a fork that exists on disk but is
/// invisible to undo (the discoverability half of H7, not data loss).
fn seam_fork_journal_unwritten() -> Result<(), String> {
    let seam = "fork:head-created-journal-unwritten";
    let root = TempRoot::new("fork-journal");
    let (status, stdout) = run_probe(
        &root.0,
        "fork-journal",
        &[
            ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
            ("CHECKPOINT_CRASH_AT", seam),
        ],
    );
    assert_killed_at(seam, status, &stdout);

    assert_all_heads_complete(&root.0, seam);
    assert!(head_json(&root.0, "side").is_some(), "fork head survived");
    assert_journal_after_death(&root.0, "fork", &["checkpoint"], seam);
    Ok(())
}

/// delete:head-removed-journal-unwritten — the name is GONE, the inverse
/// snapshot that would recreate it was never written.
fn seam_delete_removed() -> Result<(), String> {
    let seam = "delete:head-removed-journal-unwritten";
    let root = TempRoot::new("delete-removed");
    let (status, stdout) = run_probe(
        &root.0,
        "delete-removed",
        &[
            ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
            ("CHECKPOINT_CRASH_AT", seam),
        ],
    );
    assert_killed_at(seam, status, &stdout);

    assert_all_heads_complete(&root.0, seam);
    assert!(head_json(&root.0, "extra").is_none(), "the head is removed");
    assert!(head_json(&root.0, "main").is_some());
    assert_journal_after_death(&root.0, "delete", &["checkpoint"], seam);
    Ok(())
}

/// overwrite:rescue-created-head-unmoved — the losing line is NAMED, the
/// overwrite itself has NOT happened.
fn seam_overwrite_rescue() -> Result<(), String> {
    let seam = "overwrite:rescue-created-head-unmoved";
    let root = TempRoot::new("overwrite-rescue");
    let (status, stdout) = run_probe(
        &root.0,
        "overwrite-rescue",
        &[
            ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
            ("CHECKPOINT_CRASH_AT", seam),
        ],
    );
    assert_killed_at(seam, status, &stdout);

    assert_all_heads_complete(&root.0, seam);
    let rescue = head_json(&root.0, "pre-main-0817").expect("rescue named");
    let main = head_json(&root.0, "main").expect("main present");
    assert_eq!(
        main.get("checkpoint_id"),
        rescue.get("checkpoint_id"),
        "rescue sits at the losing tip, which is still main's tip"
    );
    assert_eq!(rescue.get("forked_from"), Some(&JsonValue::from("main")));
    assert_journal_after_death(&root.0, "overwrite", &["checkpoint", "checkpoint"], seam);
    Ok(())
}

/// overwrite:head-moved-journal-unwritten — both head effects done, the
/// journal entry absent.
fn seam_overwrite_moved() -> Result<(), String> {
    let seam = "overwrite:head-moved-journal-unwritten";
    let root = TempRoot::new("overwrite-moved");
    let (status, stdout) = run_probe(
        &root.0,
        "overwrite-moved",
        &[
            ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
            ("CHECKPOINT_CRASH_AT", seam),
        ],
    );
    assert_killed_at(seam, status, &stdout);

    assert_all_heads_complete(&root.0, seam);
    let rescue = head_json(&root.0, "pre-main-0817").expect("rescue named");
    let main = head_json(&root.0, "main").expect("main present");
    assert_eq!(
        main.get("previous_checkpoint_id"),
        rescue.get("checkpoint_id"),
        "main moved OFF the rescued losing tip"
    );
    assert_ne!(main.get("checkpoint_id"), rescue.get("checkpoint_id"));
    assert_journal_after_death(&root.0, "overwrite", &["checkpoint", "checkpoint"], seam);
    Ok(())
}

/// PRODUCTION LAW over every verb-declared name: armed WITHOUT the allow
/// flag, the probe runs to full completion, announces nothing, and the fork
/// lands completely including its journal entry.
fn unarmed_production_fires_no_verb_seam() -> Result<(), String> {
    for seam in VERB_CRASH_POINTS {
        let root = TempRoot::new("unarmed-verb");
        let (status, stdout) = run_probe(&root.0, "fork-journal", &[("CHECKPOINT_CRASH_AT", seam)]);
        assert!(
            status.success(),
            "unarmed run must complete for {seam}: {status}"
        );
        assert!(
            !stdout.contains("CRASH-POINT"),
            "{seam}: no announce without arming"
        );
        assert!(head_json(&root.0, "side").is_some());
        // The fork WAS journalled — the verb ran to completion.
        let scan = JournalReader::new(&root.0)
            .scan()
            .map_err(|e| e.to_string())?;
        assert!(scan.rows.iter().any(|row| {
            row.as_object().and_then(|o| o.get("command")) == Some(&JsonValue::from("fork"))
        }));
    }
    Ok(())
}

/// COVERAGE LAW: every verb-owned seam name has exactly one proof above.
fn declared_verb_seams_exactly_covered() -> Result<(), String> {
    // EXECUTED registrations (assert_killed_at only) must equal the declared
    // verb seam list exactly (constants and comments cannot
    // register coverage).
    let mut executed = PROVEN.lock().unwrap().clone();
    executed.sort();
    let mut declared = VERB_CRASH_POINTS
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>();
    declared.sort();
    assert_eq!(
        executed, declared,
        "EXECUTED verb kill proofs must equal the declared list"
    );
    Ok(())
}

fn main() {
    // SIGKILL, not abort(): no crash reporter that a holder scan running
    // beside this suite could not inspect.
    checkpoint_format::seam::set_crash_death(checkpoint_fs::process::die_without_core);
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 4 && args[1] == "--verbs-probe" {
        verbs_probe(&args[2], Path::new(&args[3]));
        return;
    }

    type Case = (&'static str, fn() -> Result<(), String>);
    let cases: Vec<Case> = vec![
        (
            "verb-seam rewound-save:rescue-created-head-unmoved",
            seam_rewound_rescue,
        ),
        (
            "verb-seam save:head-moved-current-unwritten",
            seam_first_save_current_unwritten,
        ),
        (
            "verb-seam save:head-moved-journal-unwritten",
            seam_save_head_moved,
        ),
        (
            "verb-seam fork:head-created-current-unmoved",
            seam_fork_current_unmoved,
        ),
        (
            "verb-seam fork:head-created-journal-unwritten",
            seam_fork_journal_unwritten,
        ),
        (
            "verb-seam delete:head-removed-journal-unwritten",
            seam_delete_removed,
        ),
        (
            "verb-seam overwrite:rescue-created-head-unmoved",
            seam_overwrite_rescue,
        ),
        (
            "verb-seam overwrite:head-moved-journal-unwritten",
            seam_overwrite_moved,
        ),
        (
            "unarmed flag fires no verb seam of any declared name",
            unarmed_production_fires_no_verb_seam,
        ),
        (
            "declared verb seams exactly covered by proofs",
            declared_verb_seams_exactly_covered,
        ),
    ];

    let mut failures = 0;
    for (name, case) in cases {
        print!("{name}: ");
        match case() {
            Ok(()) => println!("ok"),
            Err(reason) => {
                println!("FAILED\n  {reason}");
                failures += 1;
            }
        }
    }
    if failures > 0 {
        eprintln!("{failures} verb crash-seam case(s) failed");
        std::process::exit(1);
    }
}
