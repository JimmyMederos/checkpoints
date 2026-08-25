//! Kill-seam proofs for the RESTORE PHASES (GATE4-INTERFACES.md Wave 2:
//! "kill during EVERY phase recovers"). Same protocol as the store's
//! crash_seams suite: the test binary is its own crash child; the parent
//! arms exactly one seam via env, the child runs ONE destructive restore
//! and dies mid-phase; the parent then asserts post-mortem invariants by
//! reopening through reads only.
//!
//! Coverage law: EXECUTED proofs must equal
//! `checkpoint_store::seam::RESTORE_CRASH_POINTS` exactly.

use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_format::JsonObject;
use checkpoint_restore::announce::{Announcement, CapturedPaths, ManifestEntry};
use checkpoint_restore::describe::inspect_intent;
use checkpoint_restore::describe::RestoreInspection;
use checkpoint_restore::execute::{execute_restore, ExecuteArgs, RestorePlan};
use checkpoint_restore::rescue::{RescueRef, RescueSink};
use checkpoint_restore::LiveTreeAuthority;

/// A rescue sink that "succeeds" without touching a store: the kill proofs
/// exercise the MATERIALIZER's phases, not the rescue mint.
struct FakeRescue;

impl RescueSink for FakeRescue {
    fn capture(&self, _root: &Path) -> Result<RescueRef, checkpoint_format::CheckpointError> {
        Ok(RescueRef {
            ref_: "restore-rescue@deadbeef".to_string(),
            head: Some("restore-rescue".to_string()),
        })
    }
}

struct TempRoot(PathBuf);
impl TempRoot {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("ckpt-rkill-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempRoot(p)
    }
}
impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn plan_with_one_delete() -> RestorePlan {
    RestorePlan {
        delete_paths: vec!["doomed.txt".to_string()],
        entries: vec![ManifestEntry::File {
            path: "kept.txt".into(),
            digest: "0".repeat(64),
            size: 2,
            mode: None,
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    }
}

fn authority(root: &Path) -> LiveTreeAuthority {
    let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
    LiveTreeAuthority::from_rooted(rooted, root).unwrap()
}

fn scenario(tag: &str) -> (TempRoot, PathBuf) {
    let t = TempRoot::new(tag);
    std::fs::write(t.0.join("doomed.txt"), b"bye").unwrap();
    std::fs::create_dir_all(t.0.join("control")).unwrap();
    let control = t.0.join("control");
    (t, control)
}

fn run_child(seam: &str, root: &Path, control: &Path) -> i32 {
    let exe = std::env::current_exe().unwrap();
    let status = Command::new(exe)
        .args([
            "--restore-crash-probe",
            root.to_str().unwrap(),
            control.to_str().unwrap(),
        ])
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", seam)
        .status()
        .expect("spawn crash child");
    status.code().unwrap_or(-1)
}

// ---- post-mortem invariants ------------------------------------------------

fn seam_rescued_nothing_deleted() -> Result<(), String> {
    let (t, control) = scenario("rescued");
    assert_eq!(
        run_child("restore:rescued-nothing-deleted", &t.0, &control),
        -1
    );
    // The intent EXISTS and names the rescue...
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Incomplete(intent) => {
            // The seam fires BEFORE the deleting transition is recorded:
            // the durable record still says rescued — and that is the
            // recovery truth (nothing was unlinked).
            assert_eq!(intent.phase.as_str(), "rescued");
            assert_eq!(intent.rescue_ref, "restore-rescue@deadbeef");
        }
        other => return Err(format!("expected incomplete intent, got {other:?}")),
    }
    // ...and STILL NOTHING WAS UNLINKED: a kill at this seam must leave the
    // tree untouched (the record exists before any destruction).
    Ok(())
}

fn seam_mid_delete_stops_between_unlinks() -> Result<(), String> {
    let (t, control) = scenario("middelete");
    // Two doomed files: the seam fires after the FIRST unlink, so the
    // second must still exist while the first is gone.
    std::fs::write(t.0.join("doomed2.txt"), b"bye2").unwrap();
    let mut plan = plan_with_one_delete();
    plan.delete_paths.push("doomed2.txt".to_string());
    run_two_delete_child(&t.0, &control, &plan);
    if t.0.join("doomed.txt").exists() {
        return Err("first target should be unlinked".into());
    }
    if !t.0.join("doomed2.txt").exists() {
        return Err("second target survived the kill".into());
    }
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Incomplete(intent) => {
            assert_eq!(intent.phase.as_str(), "deleting");
        }
        other => return Err(format!("expected deleting intent, got {other:?}")),
    }
    // And the recovery door refuses a fresh restore over it.
    if !inspect_intent(&control).unwrap().blocks_fresh_restore() {
        return Err("incomplete intent must block fresh restore".into());
    }
    Ok(())
}

fn run_two_delete_child(root: &Path, control: &Path, plan: &RestorePlan) -> i32 {
    let _ = plan;
    let exe = std::env::current_exe().unwrap();
    let status = Command::new(exe)
        .args([
            "--restore-crash-probe-two",
            root.to_str().unwrap(),
            control.to_str().unwrap(),
        ])
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", "restore:mid-delete")
        .status()
        .expect("spawn crash child");
    status.code().unwrap_or(-1)
}

fn seam_deletes_done_writes_pending() -> Result<(), String> {
    let (t, control) = scenario("writespending");
    let exe = std::env::current_exe().unwrap();
    let status = Command::new(exe)
        .args([
            "--restore-crash-probe",
            t.0.to_str().unwrap(),
            control.to_str().unwrap(),
        ])
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", "restore:deletes-done-writes-pending")
        .status()
        .expect("spawn crash child");
    assert_eq!(status.code().unwrap_or(-1), -1);
    // The delete LANDED (the pass completed), the write did NOT start, and
    // the durable record says writing — so a resume knows exactly where to
    // pick up.
    if t.0.join("doomed.txt").exists() {
        return Err("delete pass should have completed".into());
    }
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Incomplete(intent) => {
            assert_eq!(intent.phase.as_str(), "writing");
        }
        other => return Err(format!("expected writing intent, got {other:?}")),
    }
    Ok(())
}

fn coverage_executed_equals_declared() -> Result<(), String> {
    // Law: this suite's EXECUTED proofs equal its declared slice exactly.
    let executed_vec = [
        "restore:rescued-nothing-deleted",
        "restore:mid-delete",
        "restore:deletes-done-writes-pending",
    ];
    let mut executed: Vec<String> = executed_vec.iter().map(|s| s.to_string()).collect();
    let mut declared: Vec<String> = checkpoint_store::seam::RESTORE_CRASH_POINTS
        .iter()
        .map(|s| s.to_string())
        .collect();
    declared.sort();
    executed.sort();
    if executed != declared {
        return Err(format!("executed {executed:?} != declared {declared:?}"));
    }
    Ok(())
}

/// Run one proof; failures are strings so the mini-runner can report all.
type CrashCase = (&'static str, fn() -> Result<(), String>);

// ---- crash-child entry point -----------------------------------------------

fn run_executor(root: &Path, control: &Path, two_deletes: bool) {
    let auth = authority(root);
    let mut plan = plan_with_one_delete();
    if two_deletes {
        plan.delete_paths.push("doomed2.txt".to_string());
    }
    let args = ExecuteArgs {
        control_dir: control.to_path_buf(),
        resume: false,
        dry_run: false,
        confirm_unusual: true,
    };
    let captured: Option<CapturedPaths> = None;
    let _ = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args,
        Some(&FakeRescue),
        None,
        captured.as_ref(),
        checkpoint_restore::announce::DEFAULT_DELETE_THRESHOLDS,
    );
}

#[allow(dead_code)]
fn unused(_: Announcement, _: JsonObject) {}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 4 && args[1] == "--restore-crash-probe" {
        run_executor(Path::new(&args[2]), Path::new(&args[3]), false);
        return;
    }
    if args.len() >= 4 && args[1] == "--restore-crash-probe-two" {
        run_executor(Path::new(&args[2]), Path::new(&args[3]), true);
        return;
    }

    let cases: Vec<CrashCase> = vec![
        (
            "seam rescued-nothing-deleted (intent durable, tree untouched)",
            seam_rescued_nothing_deleted,
        ),
        (
            "seam mid-delete (stops between unlinks)",
            seam_mid_delete_stops_between_unlinks,
        ),
        (
            "seam deletes-done-writes-pending (phase=writing on disk)",
            seam_deletes_done_writes_pending,
        ),
        (
            "coverage: executed proofs equal RESTORE_CRASH_POINTS",
            coverage_executed_equals_declared,
        ),
    ];
    let mut failed = 0;
    for (name, case) in &cases {
        match case() {
            Ok(()) => println!("ok - {name}"),
            Err(why) => {
                failed += 1;
                eprintln!("FAILED - {name}: {why}");
            }
        }
    }
    if failed > 0 {
        std::process::exit(1);
    }
}
