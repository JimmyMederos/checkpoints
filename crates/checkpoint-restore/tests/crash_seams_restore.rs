//! Kill-seam proofs for the RESTORE PHASES ("kill during EVERY phase
//! recovers"). Same protocol as the store's
//! crash_seams suite: this binary is its own crash child; the parent arms
//! exactly one seam via env, the child runs ONE destructive restore and
//! dies mid-phase.
//!
//! KILL => RECOVER: each killed scenario is then REOPENED
//! by a fresh child process, RESUMED without re-capture or re-consent, and
//! proven to reach the intended final tree while RETAINING THE ORIGINAL
//! RESCUE REFERENCE.
//!
//! Coverage law: RUNTIME-REGISTERED — every scenario pushes its seam name
//! into the proven set ONLY AFTER its kill AND recovery assertions have
//! succeeded, and the closing check asserts that executed set equals
//! `checkpoint_store::seam::RESTORE_CRASH_POINTS` exactly. A scenario that
//! stops asserting can no longer silently keep the register "covered".

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use checkpoint_restore::announce::{ManifestEntry, DEFAULT_DELETE_THRESHOLDS};
use checkpoint_restore::describe::{inspect_intent, RestoreInspection};
use checkpoint_restore::execute::{
    confirm_plan, execute_restore, ConsentToken, ExecuteArgs, RestorePlan,
};
use checkpoint_restore::LiveTreeAuthority;
use checkpoint_verbs::{RescueRef, RescueSink};

const RESCUE_REF: &str = "restore-rescue@deadbeef";

struct FakeRescue {
    panic_if_called: bool,
    /// Answer the way the store rescue does for a directory that held
    /// nothing: the named sentinel, and no head.
    nothing_to_rescue: bool,
}
impl RescueSink for FakeRescue {
    fn capture(&self, root: &Path) -> Result<RescueRef, checkpoint_format::CheckpointError> {
        if self.panic_if_called {
            panic!("resume/recovery must NOT re-capture the rescue");
        }
        if self.nothing_to_rescue {
            return Ok(RescueRef {
                ref_: checkpoint_reconcile::NOTHING_TO_RESCUE.to_string(),
                head: None,
                id: None,
                digests: None,
            });
        }
        Ok(RescueRef {
            ref_: RESCUE_REF.to_string(),
            head: Some("restore-rescue".to_string()),
            id: None,
            digests: Some(checkpoint_restore::rescue::RescueDigests::scan(root)?),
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

fn authority(root: &Path) -> LiveTreeAuthority {
    let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
    LiveTreeAuthority::from_rooted(rooted, root).unwrap()
}

/// The scenario plan shapes. Links need no blob store, so the recovery
/// children can complete without one; the TWO-LINK variant gives the
/// mid-write seam two written entries to be killed between; the TWO-HUSKS
/// variant gives the husk-pass seams two GENUINE emptied directories to be
/// killed between.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PlanKind {
    /// one doomed file + one manifest link
    Single,
    /// two doomed files + one manifest link
    TwoDeletes,
    /// one doomed file + two manifest links
    TwoLinks,
    /// two doomed files under REAL directories (emptied at effect time) +
    /// one manifest link — the husk-pass fixture
    TwoHusks,
}

fn make_plan(kind: PlanKind) -> RestorePlan {
    let delete_paths = match kind {
        PlanKind::TwoDeletes => vec!["doomed.txt".to_string(), "doomed2.txt".to_string()],
        PlanKind::TwoHusks => vec!["empty-a/f.txt".to_string(), "empty-b/f.txt".to_string()],
        _ => vec!["doomed.txt".to_string()],
    };
    let entries = match kind {
        PlanKind::TwoLinks => vec![
            ManifestEntry::Link {
                path: "link1.txt".into(),
                target: "../elsewhere".into(),
            },
            ManifestEntry::Link {
                path: "link2.txt".into(),
                target: "../elsewhere".into(),
            },
        ],
        _ => vec![ManifestEntry::Link {
            path: "link.txt".into(),
            target: "../elsewhere".into(),
        }],
    };
    RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths,
        entries,
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    }
}

fn scenario(tag: &str) -> (TempRoot, PathBuf) {
    let t = TempRoot::new(tag);
    std::fs::write(t.0.join("doomed.txt"), b"bye").unwrap();
    std::fs::create_dir_all(t.0.join("control")).unwrap();
    let control = t.0.join("control");
    (t, control)
}

/// The HUSK-PASS fixture: two GENUINE
/// directories that the delete pass truly empties, so the announcement's
/// emptied_dirs derivation names both and the husk pass has TWO real
/// rmdirs to be killed between. The manifest link survives (it lives at
/// the root), so `empty-a` and `empty-b` hold no manifest entry.
fn husk_scenario(tag: &str) -> (TempRoot, PathBuf) {
    let t = TempRoot::new(tag);
    for dir in ["empty-a", "empty-b"] {
        std::fs::create_dir_all(t.0.join(dir)).unwrap();
        std::fs::write(t.0.join(dir).join("f.txt"), b"bye").unwrap();
    }
    std::fs::create_dir_all(t.0.join("control")).unwrap();
    let control = t.0.join("control");
    (t, control)
}

fn spawn(mode: &str, root: &Path, control: &Path, seam: Option<&str>) -> i32 {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(exe);
    cmd.args([mode, root.to_str().unwrap(), control.to_str().unwrap()]);
    if let Some(seam) = seam {
        cmd.env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
            .env("CHECKPOINT_CRASH_AT", seam);
    }
    let code = cmd.status().expect("spawn restore child").code();
    // `process::abort` is a signal on Unix (no exit code) and the fast-fail
    // status 0xC0000409 on Windows; both mean "died at the seam".
    if cfg!(windows) && code == Some(0xC000_0409_u32 as i32) {
        return -1;
    }
    code.unwrap_or(-1)
}

// ---- kill + recover proofs --------------------------------------------------

fn seam_rescued_nothing_deleted() -> Result<(), String> {
    // A kill at rescued-nothing-deleted leaves the durable intent naming
    // the rescue while NOTHING was unlinked...
    let (t, control) = scenario("rescued");
    assert_eq!(
        spawn(
            "--restore-crash-probe",
            &t.0,
            &control,
            Some("restore:rescued-nothing-deleted")
        ),
        -1
    );
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Incomplete(intent) => {
            if intent.phase.as_str() != "rescued" {
                return Err(format!(
                    "durable phase was {}, expected rescued",
                    intent.phase.as_str()
                ));
            }
            if intent.rescue_ref != RESCUE_REF {
                return Err(format!("rescue ref {} not retained", intent.rescue_ref));
            }
        }
        other => return Err(format!("expected incomplete intent, got {other:?}")),
    }
    if !t.0.join("doomed.txt").exists() {
        return Err("tree was touched before any unlink may run".into());
    }
    // ...AND IT RECOVERS: a fresh process resumes to completion, retaining
    // the ORIGINAL rescue reference (re-capture would panic the sink).
    assert_eq!(spawn("--restore-resume-probe", &t.0, &control, None), 0);
    recovered_final_tree(&t.0, &control, PlanKind::Single)?;
    proven()
        .lock()
        .unwrap()
        .push("restore:rescued-nothing-deleted".to_string());
    Ok(())
}

/// The rescue that was skipped because the directory held nothing is a
/// reference like any other to the executor: a kill after it leaves an intent
/// that names it, and a resume carries it forward without capturing again.
fn nothing_to_rescue_survives_a_kill_and_a_resume() -> Result<(), String> {
    let (t, control) = scenario("nothing-to-rescue");
    assert_eq!(
        spawn(
            "--restore-crash-probe-nothing",
            &t.0,
            &control,
            Some("restore:rescued-nothing-deleted")
        ),
        -1
    );
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Incomplete(intent) => {
            if intent.rescue_ref != checkpoint_reconcile::NOTHING_TO_RESCUE
                || intent.rescue_head.is_some()
            {
                return Err(format!(
                    "the intent should record the sentinel and no head, got {} / {:?}",
                    intent.rescue_ref, intent.rescue_head
                ));
            }
        }
        other => return Err(format!("expected incomplete intent, got {other:?}")),
    }
    if !inspect_intent(&control).unwrap().blocks_fresh_restore() {
        return Err("incomplete intent must block a fresh restore".into());
    }
    // The resume child panics if it re-captures, and exits 3 unless the
    // outcome still carries the sentinel.
    assert_eq!(
        spawn("--restore-resume-probe-nothing", &t.0, &control, None),
        0
    );
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Complete(intent) => {
            if intent.rescue_ref != checkpoint_reconcile::NOTHING_TO_RESCUE {
                return Err(format!("sentinel lost on resume: {}", intent.rescue_ref));
            }
        }
        other => return Err(format!("expected a complete intent, got {other:?}")),
    }
    if t.0.join("doomed.txt").exists() {
        return Err("resume did not finish the deletes".into());
    }
    Ok(())
}

fn seam_mid_delete_stops_between_unlinks() -> Result<(), String> {
    let (t, control) = scenario("middelete");
    std::fs::write(t.0.join("doomed2.txt"), b"bye2").unwrap();
    assert_eq!(
        spawn(
            "--restore-crash-probe-two",
            &t.0,
            &control,
            Some("restore:mid-delete")
        ),
        -1
    );
    if t.0.join("doomed.txt").exists() {
        return Err("first target should be unlinked".into());
    }
    if !t.0.join("doomed2.txt").exists() {
        return Err("second target survived the kill".into());
    }
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Incomplete(intent) => {
            if intent.phase.as_str() != "deleting" {
                return Err("expected deleting phase".into());
            }
        }
        other => return Err(format!("expected deleting intent, got {other:?}")),
    }
    if !inspect_intent(&control).unwrap().blocks_fresh_restore() {
        return Err("incomplete intent must block fresh restore".into());
    }
    // RECOVERY: the resume finishes the SECOND delete too.
    assert_eq!(spawn("--restore-resume-probe-two", &t.0, &control, None), 0);
    if t.0.join("doomed2.txt").exists() {
        return Err("resume must finish the interrupted delete pass".into());
    }
    recovered_final_tree(&t.0, &control, PlanKind::Single)?;
    proven()
        .lock()
        .unwrap()
        .push("restore:mid-delete".to_string());
    Ok(())
}

fn seam_deletes_done_writes_pending() -> Result<(), String> {
    let (t, control) = scenario("writespending");
    assert_eq!(
        spawn(
            "--restore-crash-probe",
            &t.0,
            &control,
            Some("restore:deletes-done-writes-pending")
        ),
        -1
    );
    if t.0.join("doomed.txt").exists() {
        return Err("delete pass should have completed".into());
    }
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Incomplete(intent) => {
            if intent.phase.as_str() != "writing" {
                return Err(format!(
                    "expected writing phase, got {}",
                    intent.phase.as_str()
                ));
            }
        }
        other => return Err(format!("expected writing intent, got {other:?}")),
    }
    // RECOVERY: the resume drives the write pass to completion.
    assert_eq!(spawn("--restore-resume-probe", &t.0, &control, None), 0);
    recovered_final_tree(&t.0, &control, PlanKind::Single)?;
    proven()
        .lock()
        .unwrap()
        .push("restore:deletes-done-writes-pending".to_string());
    Ok(())
}

fn seam_mid_write_stops_between_writes() -> Result<(), String> {
    // A kill between two entry writes: deletes precede writes (the doomed
    // file is already gone), link#1 has landed, link#2 has NOT.
    let (t, control) = scenario("midwrite");
    assert_eq!(
        spawn(
            "--restore-crash-probe-links",
            &t.0,
            &control,
            Some("restore:mid-write")
        ),
        -1
    );
    if t.0.join("doomed.txt").exists() {
        return Err("delete pass should have completed before writes".into());
    }
    match std::fs::read_link(t.0.join("link1.txt")) {
        Ok(target) if target.to_str() == Some("../elsewhere") => {}
        other => return Err(format!("first link should be written, got {other:?}")),
    }
    if t.0.join("link2.txt").symlink_metadata().is_ok() {
        return Err("second link must be absent — killed between writes".into());
    }
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Incomplete(intent) => {
            if intent.phase.as_str() != "writing" {
                return Err(format!(
                    "expected writing phase, got {}",
                    intent.phase.as_str()
                ));
            }
        }
        other => return Err(format!("expected writing intent, got {other:?}")),
    }
    // RECOVERY: the resume finishes the SECOND write too — no re-capture.
    assert_eq!(
        spawn("--restore-resume-probe-links", &t.0, &control, None),
        0
    );
    recovered_final_tree(&t.0, &control, PlanKind::TwoLinks)?;
    proven()
        .lock()
        .unwrap()
        .push("restore:mid-write".to_string());
    Ok(())
}

fn seam_writes_done_husks_pending() -> Result<(), String> {
    // A kill AFTER every write landed but BEFORE the husk pass runs.
    let (t, control) = scenario("huskspending");
    assert_eq!(
        spawn(
            "--restore-crash-probe",
            &t.0,
            &control,
            Some("restore:writes-done-husks-pending")
        ),
        -1
    );
    if t.0.join("doomed.txt").exists() {
        return Err("deletes should have completed".into());
    }
    match std::fs::read_link(t.0.join("link.txt")) {
        Ok(target) if target.to_str() == Some("../elsewhere") => {}
        other => return Err(format!("all writes should have landed, got {other:?}")),
    }
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Incomplete(intent) => {
            if intent.phase.as_str() != "writing" {
                return Err(format!(
                    "expected writing phase, got {}",
                    intent.phase.as_str()
                ));
            }
        }
        other => return Err(format!("expected writing intent, got {other:?}")),
    }
    // RECOVERY: the resume runs husks + finalize to completion.
    assert_eq!(spawn("--restore-resume-probe", &t.0, &control, None), 0);
    recovered_final_tree(&t.0, &control, PlanKind::Single)?;
    proven()
        .lock()
        .unwrap()
        .push("restore:writes-done-husks-pending".to_string());
    Ok(())
}

fn seam_husks_done_complete_pending() -> Result<(), String> {
    // A kill AFTER the husk pass but BEFORE finalize: everything is on
    // disk — including BOTH emptied directories removed — yet the intent
    // still reads WRITING — never complete.
    let (t, control) = husk_scenario("completepending");
    assert_eq!(
        spawn(
            "--restore-crash-probe-husks",
            &t.0,
            &control,
            Some("restore:husks-done-complete-pending")
        ),
        -1
    );
    if t.0.join("empty-a").exists() || t.0.join("empty-b").exists() {
        return Err("the husk pass should have completed before the seam".into());
    }
    match std::fs::read_link(t.0.join("link.txt")) {
        Ok(target) if target.to_str() == Some("../elsewhere") => {}
        other => return Err(format!("writes should have landed, got {other:?}")),
    }
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Incomplete(intent) => {
            if intent.phase.as_str() != "writing" {
                return Err(format!(
                    "intent must still say writing before finalize, got {}",
                    intent.phase.as_str()
                ));
            }
        }
        RestoreInspection::Complete(_) => return Err("intent must NOT be complete yet".into()),
        other => return Err(format!("expected an intent, got {other:?}")),
    }
    // RECOVERY: the resume only marks Complete — nothing else to redo.
    assert_eq!(
        spawn("--restore-resume-probe-husks", &t.0, &control, None),
        0
    );
    recovered_final_tree(&t.0, &control, PlanKind::TwoHusks)?;
    proven()
        .lock()
        .unwrap()
        .push("restore:husks-done-complete-pending".to_string());
    Ok(())
}

fn seam_mid_husk_stops_between_rmdirs() -> Result<(), String> {
    // A kill between two HUSK REMOVALS (same fixture shape): the first
    // emptied directory is GONE, the second is STILL PRESENT, and the
    // durable intent reads WRITING.
    let (t, control) = husk_scenario("midhusk");
    assert_eq!(
        spawn(
            "--restore-crash-probe-husks",
            &t.0,
            &control,
            Some("restore:mid-husk")
        ),
        -1
    );
    if t.0.join("empty-a").exists() {
        return Err("first husk should be removed".into());
    }
    if !t.0.join("empty-b").exists() {
        return Err("second husk must survive the kill".into());
    }
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Incomplete(intent) => {
            if intent.phase.as_str() != "writing" {
                return Err(format!(
                    "expected writing phase, got {}",
                    intent.phase.as_str()
                ));
            }
        }
        other => return Err(format!("expected writing intent, got {other:?}")),
    }
    // RECOVERY: the resume removes the SECOND husk too and completes.
    assert_eq!(
        spawn("--restore-resume-probe-husks", &t.0, &control, None),
        0
    );
    if t.0.join("empty-b").exists() {
        return Err("resume must finish the interrupted husk pass".into());
    }
    recovered_final_tree(&t.0, &control, PlanKind::TwoHusks)?;
    proven()
        .lock()
        .unwrap()
        .push("restore:mid-husk".to_string());
    Ok(())
}

/// The shared post-recovery end state: every planned effect landed, the
/// intent reads COMPLETE with the ORIGINAL rescue ref, and it no longer
/// blocks a future restore.
fn recovered_final_tree(root: &Path, control: &Path, kind: PlanKind) -> Result<(), String> {
    if root.join("doomed.txt").exists() || root.join("doomed2.txt").exists() {
        return Err("final tree still holds doomed files".into());
    }
    if kind == PlanKind::TwoHusks
        && (root.join("empty-a").exists() || root.join("empty-b").exists())
    {
        return Err("final tree still holds emptied husk directories".into());
    }
    let links = match kind {
        PlanKind::TwoLinks => vec!["link1.txt", "link2.txt"],
        _ => vec!["link.txt"],
    };
    for link in links {
        match std::fs::read_link(root.join(link)) {
            Ok(target) => {
                if target.to_str() != Some("../elsewhere") {
                    return Err(format!("{link} target wrong"));
                }
            }
            Err(e) => return Err(format!("{link} written: {e}")),
        }
    }
    match inspect_intent(control).unwrap() {
        RestoreInspection::Complete(intent) => {
            if intent.rescue_ref != RESCUE_REF {
                return Err(format!("original rescue ref lost: {}", intent.rescue_ref));
            }
            if intent.finished_at.is_none() {
                return Err("complete intent has no finished_at".into());
            }
        }
        other => {
            return Err(format!(
                "expected complete intent after recovery, got {other:?}"
            ))
        }
    }
    Ok(())
}

/// The RUNTIME-REGISTERED proven set: a
/// scenario's seam counts as covered ONLY when the scenario actually ran
/// its kill AND recovery assertions to completion — registration happens
/// at the end of each scenario function, never up front.
fn proven() -> &'static Mutex<Vec<String>> {
    static P: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(Vec::new()))
}

fn coverage_executed_equals_declared() -> Result<(), String> {
    let mut executed: Vec<String> = proven().lock().unwrap().clone();
    executed.sort();
    let mut declared: Vec<String> = checkpoint_store::seam::RESTORE_CRASH_POINTS
        .iter()
        .map(|s| s.to_string())
        .collect();
    declared.sort();
    if executed != declared {
        return Err(format!("executed {executed:?} != declared {declared:?}"));
    }
    Ok(())
}

/// Run one proof; failures are strings so the mini-runner can report all.
type CrashCase = (&'static str, fn() -> Result<(), String>);

// ---- crash-child entry points ----------------------------------------------

fn build_args(control: &Path, resume: bool) -> ExecuteArgs {
    ExecuteArgs {
        control_dir: control.to_path_buf(),
        resume,
        dry_run: false,
    }
}

fn run_executor(root: &Path, control: &Path, kind: PlanKind, resume: bool) {
    run_executor_as(root, control, kind, resume, false)
}

fn run_executor_as(
    root: &Path,
    control: &Path,
    kind: PlanKind,
    resume: bool,
    nothing_to_rescue: bool,
) {
    let auth = authority(root);
    let plan = make_plan(kind);
    // The SAME plan is rebuilt deterministically here, so the token binds
    // identically across processes — exactly what resume binding demands.
    // On a RESUME no new confirmation input is reachable: the receipt comes
    // from the recorded intent. Fresh children DO mint one.
    // On a RESUME no new confirmation input exists or is reachable: the
    // receipt lives in the recorded intent. Fresh children mint one.
    let token: Option<ConsentToken> = if resume {
        None
    } else {
        Some(confirm_plan(&auth, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap())
    };
    let args = build_args(control, resume);
    match execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args,
        token.as_ref(),
        Some(&FakeRescue {
            panic_if_called: resume,
            nothing_to_rescue,
        }),
        None,
        None,
        DEFAULT_DELETE_THRESHOLDS,
    ) {
        Ok(outcome) => {
            let expected = if nothing_to_rescue {
                checkpoint_reconcile::NOTHING_TO_RESCUE
            } else {
                RESCUE_REF
            };
            if resume && outcome.rescue_ref.as_deref() != Some(expected) {
                eprintln!("FAILED: original rescue ref not retained");
                std::process::exit(3);
            }
        }
        Err(e) => {
            eprintln!("child executor refused: {} ({})", e.code, e.message);
            std::process::exit(4);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 4 {
        let root = Path::new(&args[2]);
        let control = Path::new(&args[3]);
        match args[1].as_str() {
            "--restore-crash-probe" => run_executor(root, control, PlanKind::Single, false),
            "--restore-crash-probe-two" => run_executor(root, control, PlanKind::TwoDeletes, false),
            "--restore-crash-probe-links" => run_executor(root, control, PlanKind::TwoLinks, false),
            "--restore-crash-probe-husks" => run_executor(root, control, PlanKind::TwoHusks, false),
            "--restore-crash-probe-nothing" => {
                run_executor_as(root, control, PlanKind::Single, false, true)
            }
            "--restore-resume-probe-nothing" => {
                run_executor_as(root, control, PlanKind::Single, true, true)
            }
            "--restore-resume-probe" => run_executor(root, control, PlanKind::Single, true),
            "--restore-resume-probe-two" => run_executor(root, control, PlanKind::TwoDeletes, true),
            "--restore-resume-probe-links" => run_executor(root, control, PlanKind::TwoLinks, true),
            "--restore-resume-probe-husks" => run_executor(root, control, PlanKind::TwoHusks, true),
            _ => {}
        }
        return;
    }

    let cases: Vec<CrashCase> = vec![
        (
            "a skipped rescue (nothing to rescue) survives a kill AND a resume",
            nothing_to_rescue_survives_a_kill_and_a_resume,
        ),
        (
            "seam rescued-nothing-deleted kills AND recovers",
            seam_rescued_nothing_deleted,
        ),
        (
            "seam mid-delete kills AND recovers",
            seam_mid_delete_stops_between_unlinks,
        ),
        (
            "seam deletes-done-writes-pending kills AND recovers",
            seam_deletes_done_writes_pending,
        ),
        (
            "seam mid-write kills AND recovers",
            seam_mid_write_stops_between_writes,
        ),
        (
            "seam writes-done-husks-pending kills AND recovers",
            seam_writes_done_husks_pending,
        ),
        (
            "seam mid-husk kills AND recovers",
            seam_mid_husk_stops_between_rmdirs,
        ),
        (
            "seam husks-done-complete-pending kills AND recovers",
            seam_husks_done_complete_pending,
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
