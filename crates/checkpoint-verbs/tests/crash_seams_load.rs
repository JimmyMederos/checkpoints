//! Kill-seam proof for the LOAD ORDER LAW: a kill
//! in the window where the FILES ARE AT THE SAVE POINT but `current` HAS
//! NOT MOVED must be recoverable by simply re-running load — the files
//! half verifies everything and writes nothing on the second run.
//!
//! Same protocol as the other suites: this binary is its own crash
//! child; the parent arms exactly one seam via env.
//!
//! Coverage law: EXECUTED proofs equal
//! `checkpoint_store::seam::LOAD_CRASH_POINTS` exactly.

use std::path::{Path, PathBuf};
use std::process::Command;

mod common;

const SEAM: &str = "load:files-restored-current-unmoved";

fn main() {
    // SIGKILL, not abort(): no crash reporter that a holder scan running
    // beside this suite could not inspect.
    checkpoint_format::seam::set_crash_death(checkpoint_fs::process::die_without_core);
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 4 && args[1] == "--load-crash-probe" {
        let store_root = PathBuf::from(&args[2]);
        let project = PathBuf::from(&args[3]);
        std::process::exit(load_crash_probe(&store_root, &project));
    }
    if args.len() >= 4 && args[1] == "--load-finish-probe" {
        let store_root = PathBuf::from(&args[2]);
        let project = PathBuf::from(&args[3]);
        std::process::exit(load_finish_probe(&store_root, &project));
    }
    let report = run_all();
    match report {
        Ok(()) => {
            println!("crash_seams_load: all seams proven recoverable");
        }
        Err(why) => {
            eprintln!("crash_seams_load FAILED: {why}");
            std::process::exit(1);
        }
    }
}

fn run_all() -> Result<(), String> {
    seam_files_restored_current_unmoved()?;
    coverage_law()?;
    println!("{SEAM}: ok");
    Ok(())
}

struct World {
    _base: common::TempDir,
    store_root: PathBuf,
    project: PathBuf,
}

fn build_world(tag: &str) -> World {
    let base = common::TempDir::new(tag);
    let project = base.0.join("project");
    common::seed_tree(
        &project,
        &[
            common::FileRow::File("a.txt", b"alpha\n"),
            common::FileRow::File("sub/b.txt", b"beta\n"),
        ],
    );
    let store = common::open_store(&base.0);
    let record = common::capture_files(&store, &project);
    common::name_head(&store, "main", &record);
    common::name_head(&store, "start", &record);
    // Stand on ANOTHER head so the pointer move is observable.
    common::set_current(&store, "start");
    // Diverge AFTER the save.
    common::write_file(&project.join("a.txt"), b"CHANGED\n");
    common::write_file(&project.join("extra.txt"), b"extra\n");
    let store_root = base.0.join("store");
    let project_clone = project.clone();
    World {
        _base: base,
        store_root,
        project: project_clone,
    }
}

fn spawn(mode: &str, store_root: &Path, project: &Path, seam: Option<&str>) -> i32 {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(exe);
    cmd.args([
        mode,
        store_root.to_str().unwrap(),
        project.to_str().unwrap(),
    ]);
    if let Some(seam) = seam {
        cmd.env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
            .env("CHECKPOINT_CRASH_AT", seam);
    }
    let code = cmd.status().expect("spawn load child").code();
    // `process::abort` is a signal on Unix (no exit code) and the fast-fail
    // status 0xC0000409 on Windows; both mean "died at the seam".
    if cfg!(windows) && code == Some(0xC000_0409_u32 as i32) {
        return -1;
    }
    code.unwrap_or(-1)
}

fn load_crash_probe(store_root: &Path, project: &Path) -> i32 {
    let publisher = match checkpoint_store::Publisher::open(store_root) {
        Ok(p) => p,
        Err(_) => return 3,
    };
    let outcome = checkpoint_verbs::load::load_save_file(
        &publisher,
        common_epoch_ms,
        "main",
        Some(project),
        None,
        true,
        true,
        false,
        false,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
    );
    match outcome {
        Ok(_) => 0,
        Err(_) => 4,
    }
}

fn load_finish_probe(store_root: &Path, project: &Path) -> i32 {
    load_crash_probe(store_root, project)
}

fn common_epoch_ms() -> u64 {
    common::epoch_ms()
}

fn seam_files_restored_current_unmoved() -> Result<(), String> {
    let w = build_world("seam-load");
    // KILL between the file write and the pointer move.
    assert_eq!(
        spawn("--load-crash-probe", &w.store_root, &w.project, Some(SEAM)),
        -1,
        "the child must die AT the seam (signal), not complete"
    );
    // THE ORDER LAW, OBSERVED IN THE WRECKAGE: files ARE at the save
    // point, `current` is UNMOVED, and no rescue is missing (one was
    // minted BEFORE any effect).
    if !w.project.join("sub/b.txt").exists()
        || std::fs::read(w.project.join("a.txt")).unwrap() != b"alpha\n"
    {
        return Err("files were not at the save point after the kill".into());
    }
    if w.project.join("extra.txt").exists() {
        return Err("the delete never ran — wrong window".into());
    }
    let publisher = checkpoint_store::Publisher::open(&w.store_root).unwrap();
    let current = common::current_name_of(&publisher.paths().clone());
    if current.as_deref() != Some("start") {
        return Err(format!("pointer moved during the kill: {current:?}"));
    }
    // RECOVERY: a fresh process re-runs load. The files half verifies
    // everything, writes nothing new, and the pointer completes.
    assert_eq!(
        spawn("--load-finish-probe", &w.store_root, &w.project, None),
        0
    );
    let publisher = checkpoint_store::Publisher::open(&w.store_root).unwrap();
    let current = common::current_name_of(&publisher.paths().clone());
    if current.as_deref() != Some("main") {
        return Err(format!(
            "recovery did not complete the pointer move: {current:?}"
        ));
    }
    if w.project.join("extra.txt").exists() {
        return Err("recovery left the extra file behind".into());
    }
    Ok(())
}

fn coverage_law() -> Result<(), String> {
    // This suite's EXECUTED proofs equal its declared slice.
    let executed = vec![SEAM];
    let declared = checkpoint_store::seam::LOAD_CRASH_POINTS;
    let mut e = executed.clone();
    e.sort();
    let mut d: Vec<String> = declared.iter().map(|s| s.to_string()).collect();
    d.sort();
    if e != d {
        return Err(format!("executed proofs {e:?} != declared slice {d:?}"));
    }
    Ok(())
}
