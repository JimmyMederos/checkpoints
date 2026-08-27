use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;

use checkpoint_format::{ContentHash, JsonObject, JsonValue, RecordId};
use checkpoint_restore::announce::{CapturedPaths, ManifestEntry, DEFAULT_DELETE_THRESHOLDS};
use checkpoint_restore::execute::{confirm_plan, execute_restore, ExecuteArgs, RestorePlan};
use checkpoint_restore::rescue::{RescueRef, RescueSink};
use checkpoint_restore::LiveTreeAuthority;

use super::common::{
    capture_files, current_name, epoch_ms, name_head, open_store, read_head, rescue_heads,
    seed_tree, set_current, write_file, FileRow, StoreFixture, TempDir,
};
use super::support::{args, authority, files_payload, put_blob, sha, FakeRescue, THRESHOLDS};

// ---------------------------------------------------------------------------
// restore-ceremony.mjs — THE REAL-BINARY RUNGS. The TS probe's evidence is
// USER-VISIBLE behavior in a process the harness does not share memory
// with: the measured consequence printed by a dry run, the refusal
// sentence when no yes was given, and the rescue line plus pointer move
// after a consented run. There is no CLI binary yet, so this lane maps
// those rungs onto OUT-OF-PROCESS invocations of the same public verb the
// CLI will call (`checkpoint load <name> --root <dir> [--yes]` <=>
// `load_save_file(publisher, now, name, Some(root), ..., yes)`): the test
// spawns the runner compilation of ITSELF (`--ceremony-probe <store_root>
// <project_root> <phase>`) and asserts on the child's STDOUT.

/// The drift file's bytes: the measured delete count/bytes on the dry-run
/// announcement are computed from THIS file on disk.
const DRIFT_BYTES: &[u8] = b"doomed-drift\n";

struct CeremonyWorld {
    base: TempDir,
    store: StoreFixture,
    project: std::path::PathBuf,
}

/// Snapshot-then-diverge: head "main" holds the snapshot; the SAME tree is
/// then diverged (a.txt edited + drift.txt added) and captured as "later";
/// current stands on "later". Loading "main" therefore has one real delete
/// (drift.txt) and one overwrite (a.txt), and the pointer genuinely moves
/// back from "later" to "main".
fn ceremony_world() -> CeremonyWorld {
    let base = TempDir::new("ceremony-real");
    let project = base.0.join("project");
    seed_tree(
        &project,
        &[
            FileRow::File("a.txt", b"ALPHA\n"),
            FileRow::File("kept.txt", b"kept\n"),
        ],
    );
    let store = open_store(&base.0);
    let main_record = capture_files(&store, &project);
    name_head(&store, "main", &main_record);
    set_current(&store, "main");
    // Diverge, then capture the diverged state on its own head.
    write_file(&project.join("a.txt"), b"CHANGED\n");
    write_file(&project.join("drift.txt"), DRIFT_BYTES);
    let later_record = capture_files(&store, &project);
    name_head(&store, "later", &later_record);
    set_current(&store, "later");
    CeremonyWorld {
        base,
        store,
        project,
    }
}

/// Rescue-head names over an ALREADY-OPEN publisher (the child process
/// re-opens the parent's disposable store, so the common fixture's open
/// door is not usable here).
fn rescue_head_names(publisher: &checkpoint_store::Publisher, basis: &str) -> Vec<String> {
    use checkpoint_history::heads::HeadStoreReader;
    let reader = HeadStoreReader::new(
        &publisher.paths().heads_dir,
        &publisher.paths().current_file,
    );
    reader
        .list()
        .unwrap()
        .into_iter()
        .filter_map(|h| match h.as_object().and_then(|o| o.get("name")) {
            Some(JsonValue::Str(n)) if n.starts_with(&format!("pre-{basis}-")) => Some(n.clone()),
            _ => None,
        })
        .collect()
}

/// The child half of the ceremony probe: runs ONE phase of the real
/// ceremony against the fixture world the parent built, printing the same
/// user-visible lines the TS probe asserts on. Exit code 0 = rung held.
fn ceremony_child(store_root_str: &str, project_str: &str, phase: &str) -> i32 {
    let store_root = Path::new(store_root_str);
    let project = Path::new(project_str);
    let publisher = match checkpoint_store::Publisher::open(store_root) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("child cannot open store: {} ({})", e.code, e.message);
            return 2;
        }
    };

    match phase {
        "dry" => {
            let outcome = match checkpoint_verbs::load::load_save_file(
                &publisher,
                epoch_ms,
                "main",
                Some(project),
                None,
                false, // yes: a dry run needs no consent...
                true,  // confirm_unusual
                false,
                true, // dry_run
                THRESHOLDS,
            ) {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("dry run refused unexpectedly: {} ({})", e.code, e.message);
                    return 3;
                }
            };
            assert!(outcome.dry_run);
            // MEASURED CONSEQUENCE: the lines carry the measured delete
            // count and byte total (render_announcement output).
            assert!(
                outcome
                    .lines
                    .iter()
                    .any(|l| l.contains("DELETE") && l.contains("1 file(s)")),
                "dry lines must carry the measured count: {:?}",
                outcome.lines
            );
            assert!(
                outcome
                    .lines
                    .iter()
                    .any(|l| l.contains(&format!("{} bytes", DRIFT_BYTES.len()))),
                "dry lines must carry the measured bytes: {:?}",
                outcome.lines
            );
            for line in &outcome.lines {
                println!("{line}");
            }
            // THE TREE IS UNCHANGED and NO RESCUE HEAD was minted.
            assert_eq!(std::fs::read(project.join("a.txt")).unwrap(), b"CHANGED\n");
            assert!(project.join("drift.txt").exists());
            assert!(
                rescue_head_names(&publisher, "load").is_empty(),
                "a dry run must mint no rescue head"
            );
        }
        "refuse" => {
            let err = match checkpoint_verbs::load::load_save_file(
                &publisher,
                epoch_ms,
                "main",
                Some(project),
                None,
                false, // yes=false -> the ceremony refuses
                true,
                false,
                false,
                THRESHOLDS,
            ) {
                Ok(_) => {
                    eprintln!("destructive load ran WITHOUT yes");
                    return 3;
                }
                Err(e) => e,
            };
            assert_eq!(err.code, "ceremony/confirmation-required");
            assert!(
                err.message.contains("RESTORES YOUR FILES"),
                "the refusal sentence must be the loud one: {}",
                err.message
            );
            println!("REFUSAL: {}", err.message);
            // Nothing happened.
            assert_eq!(std::fs::read(project.join("a.txt")).unwrap(), b"CHANGED\n");
            assert!(project.join("drift.txt").exists());
            assert!(rescue_head_names(&publisher, "load").is_empty());
        }
        "exec" => {
            // THE POINTER IS OBSERVED THROUGH THE STORE, in-process: where
            // current stands before and after the consented load.
            use checkpoint_history::heads::HeadStoreReader;
            let pointer = || {
                let reader = HeadStoreReader::new(
                    &publisher.paths().heads_dir,
                    &publisher.paths().current_file,
                );
                match reader.current().unwrap() {
                    checkpoint_history::heads::CurrentHead::Name(v) => {
                        v.as_str().map(str::to_string)
                    }
                    _ => None,
                }
            };
            let before = pointer().unwrap_or_default();
            let outcome = match checkpoint_verbs::load::load_save_file(
                &publisher,
                epoch_ms,
                "main",
                Some(project),
                None,
                true, // yes=true -> the rung goes through
                true,
                false,
                false,
                THRESHOLDS,
            ) {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("consented load refused: {} ({})", e.code, e.message);
                    return 3;
                }
            };
            for line in &outcome.lines {
                println!("{line}");
            }
            println!("PREVIOUS {before}");
            println!("CURRENT {}", pointer().unwrap_or_default());
            // FILES FIRST, THEN POINTER: the tree is back at the snapshot
            // and the drift file is gone...
            assert_eq!(outcome.deleted, vec!["drift.txt".to_string()]);
            assert_eq!(std::fs::read(project.join("a.txt")).unwrap(), b"ALPHA\n");
            assert!(!project.join("drift.txt").exists());
            // ...and only THEN is current the loaded save file's head.
            assert_eq!(outcome.current.as_deref(), Some("main"));
        }
        other => {
            eprintln!("unknown ceremony probe phase: {other}");
            return 2;
        }
    }
    0
}

/// Locate the harness=false runner compilation of THIS SAME FILE. It shares
/// the deps directory with every test binary; the name is stable up to
/// cargo's hash suffix, so pick the newest match. The child MUST be the
/// runner build: only its `main` understands `--ceremony-probe` (a libtest
/// binary would refuse the unknown flag).
fn runner_exe() -> std::path::PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe
        .parent()
        .expect("current_exe has a parent")
        .to_path_buf();
    let mut best: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
    for entry in std::fs::read_dir(&dir).expect("deps dir readable") {
        let p = entry.expect("deps entry").path();
        if !p.is_file() {
            continue;
        }
        let name_ok = p
            .file_stem()
            .map(|n| n.to_string_lossy().starts_with("g4_conf_runner-"))
            .unwrap_or(false);
        let ext_ok = matches!(
            p.extension().map(|e| e.to_string_lossy()).as_deref(),
            None | Some("exe")
        );
        if !(name_ok && ext_ok) {
            continue;
        }
        let mtime = p.metadata().expect("runner metadata").modified().unwrap();
        if best.as_ref().is_none_or(|(t, _)| mtime > *t) {
            best = Some((mtime, p));
        }
    }
    best.expect("g4_conf_runner binary not found next to this test")
        .1
}

// The libtest lane runs the identical parent probe through this shim (the
// runner compilation strips it and calls the body from main directly).
#[cfg(test)]
#[test]
fn ceremony_real_binary_rungs() {
    ceremony_real_binary_rungs_probe();
}

/// The parent half: builds the fixture world, then drives the REAL
/// out-of-process rungs in order, asserting on the child's stdout.
fn ceremony_real_binary_rungs_probe() {
    use std::process::Command;

    let w = ceremony_world();
    let exe = runner_exe();
    let run_phase = |phase: &str| {
        let out = Command::new(&exe)
            .args([
                "--ceremony-probe",
                w.store.store_root.to_str().unwrap(),
                w.project.to_str().unwrap(),
                phase,
            ])
            .output()
            .expect("spawn ceremony probe child");
        (
            out.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    };

    // RUNG dry: another PROCESS prints the measured consequence.
    let (ok, text) = run_phase("dry");
    assert!(ok, "dry-phase child failed:\n{text}");
    assert!(
        text.contains("1 file(s)") && text.contains("DELETE"),
        "stdout must carry the measured delete count:\n{text}"
    );
    assert!(
        text.contains(&format!("{} bytes", DRIFT_BYTES.len())),
        "stdout must carry the measured byte total:\n{text}"
    );

    // RUNG refuse: without yes, the loud sentence comes out of a real
    // process and nothing was touched (child asserted that internally).
    let (ok, text) = run_phase("refuse");
    assert!(ok, "refuse-phase child failed:\n{text}");
    assert!(
        text.contains("RESTORES YOUR FILES"),
        "stdout must carry the refusal sentence:\n{text}"
    );

    // RUNG exec: yes mints the rescue BEFORE writing and moves the pointer.
    let before = current_name(&w.store);
    let (ok, text) = run_phase("exec");
    assert!(ok, "exec-phase child failed:\n{text}");
    assert!(
        text.contains("rescued the pre-load tree as checkpoint pre-load-"),
        "stdout must carry the rescue line:\n{text}"
    );
    assert!(text.contains("PREVIOUS later"), "\n{text}");
    // AND THE MAIN HEAD MOVED: current left "later" onto the loaded head.
    assert_eq!(before.as_deref(), Some("later"));
    assert_eq!(current_name(&w.store).as_deref(), Some("main"));
}

// ---------------------------------------------------------------------------
// THE MINI-RUNNER (the `g4_conf_runner` compilation, `harness = false`,
// modeled on crash_seams_restore.rs): main dispatches the out-of-process
// ceremony child, and with no probe args drives the parent rung itself.
pub(super) fn runner_main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 5 && args[1] == "--ceremony-probe" {
        std::process::exit(ceremony_child(&args[2], &args[3], &args[4]));
    }
    ceremony_real_binary_rungs_probe();
    println!("ok - ceremony_real_binary_rungs");
}

#[test]
fn leaving_clause_names_the_previous_head_regression() {
    // REGRESSION GUARD (found by the ceremony probe): CurrentHead::Name
    // carries the bare name value; misreading it silently dropped
    // LoadOutcome.previous and degraded the leaving clause.
    let base = TempDir::new("leaving");
    let project = base.0.join("project");
    seed_tree(&project, &[FileRow::File("a.txt", b"alpha\n")]);
    let store = open_store(&base.0);
    let record = capture_files(&store, &project);
    name_head(&store, "main", &record);
    name_head(&store, "PREVIOUS", &record);
    set_current(&store, "PREVIOUS");
    std::fs::write(project.join(".secodeignore"), "").unwrap();
    let out = checkpoint_verbs::load::load_save_file(
        &store.publisher,
        epoch_ms,
        "main",
        Some(&project),
        None,
        false,
        true,
        false,
        true, // dry run: pointer not yet moved
        DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_or_else(|e| panic!("dry load refused: {} {}", e.code, e.message));
    assert!(
        out.lines[0].contains("you are leaving"),
        "leaving clause lost: {:?}",
        out.lines[0]
    );
    assert!(out.lines[0].contains("PREVIOUS"));
}
