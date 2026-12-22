//! Kill-seam proofs for the RESTORE PHASES ("kill during EVERY phase
//! recovers"). Same protocol as the store's
//! crash_seams suite: this binary is its own crash child; the parent arms
//! exactly one seam via env, the child runs ONE destructive restore and
//! dies mid-phase.
//!
//! KILL => RECOVER: each killed scenario is then REOPENED
//! by a fresh child process that SUPERSEDES the interrupted record (what
//! `--continue` does): a fresh run that asks for consent and takes its OWN
//! rescue of the tree as it is now. Nothing is ever resumed on the dead
//! process's rescue (docs/HAZARDS.md H133). Each recovery is proven to reach
//! the intended final tree while the record RETAINS THE ORIGINAL RESCUE
//! REFERENCE as its origin and lists the new one beside it.
//!
//! Coverage law: RUNTIME-REGISTERED — every scenario pushes its seam name
//! into the proven set ONLY AFTER its kill AND recovery assertions have
//! succeeded, and the closing check asserts that executed set equals
//! `checkpoint_store::seam::RESTORE_CRASH_POINTS` exactly. A scenario that
//! stops asserting can no longer silently keep the register "covered".

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use checkpoint_reconcile::announce::{ManifestEntry, DEFAULT_DELETE_THRESHOLDS};
use checkpoint_reconcile::describe::{
    inspect_intent, RestoreInspection, RestoreTarget, VERB_RESTORE_FILES,
};
use checkpoint_reconcile::execute::{
    confirm_plan, execute_restore_with, RestoreContext, RestorePlan,
};
use checkpoint_reconcile::LiveTreeAuthority;
use checkpoint_verbs::{RescueRef, RescueSink};

#[path = "crash_seams_restore/abort_dir.rs"]
mod abort_dir;
mod common;
use common::FixtureControl;

const RESCUE_REF: &str = "restore-rescue@deadbeef";
/// The rescue the RECOVERY run takes of the tree as it found it.
const RECOVERY_RESCUE_REF: &str = "restore-rescue@feedface";

struct FakeRescue {
    /// The ref this capture answers with.
    ref_: &'static str,
    /// Answer the way the store rescue does for a directory that held
    /// nothing: the named sentinel, and no head.
    nothing_to_rescue: bool,
}
impl RescueSink for FakeRescue {
    fn capture(&self, root: &Path) -> Result<RescueRef, checkpoint_format::CheckpointError> {
        if self.nothing_to_rescue {
            return Ok(RescueRef {
                ref_: checkpoint_reconcile::NOTHING_TO_RESCUE.to_string(),
                head: None,
                id: None,
                digests: None,
            });
        }
        Ok(RescueRef {
            ref_: self.ref_.to_string(),
            head: Some("restore-rescue".to_string()),
            id: None,
            digests: Some(checkpoint_reconcile::RescueDigests::scan(root)?),
        })
    }
}

struct TempRoot(PathBuf);
impl TempRoot {
    fn new(tag: &str) -> Self {
        Self(common::unique_temp(&format!("rkill-{tag}")))
    }
}
impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
        let _ = checkpoint_testdir::remove_tree(&blob_store(&self.0));
    }
}

/// The bytes a written entry holds where it is a regular file.
const WRITTEN_BODY: &[u8] = b"restored\n";

/// The blob store of a scenario whose written entries are regular files:
/// beside the root, never inside the tree the restore works on.
fn blob_store(root: &Path) -> PathBuf {
    PathBuf::from(format!("{}-blobs", root.display()))
}

/// On Windows, a seam the restore can be killed at after it wrote a link
/// leaves a tree no recovery can rescue: capture refuses any link there
/// (`fs/link-unsupported`, docs/HAZARDS.md W10), so `--continue` stops until
/// the link is moved out. Those scenarios write regular files on Windows;
/// the seams killed before any write keep their links on every platform.
/// The children see the choice as the scenario's blob store existing.
fn files_on_windows(t: &TempRoot) {
    if cfg!(windows) {
        put_blob(&blob_store(&t.0), WRITTEN_BODY);
    }
}

fn put_blob(store: &Path, bytes: &[u8]) {
    let hash = digest_of(bytes);
    let shard = checkpoint_format::layout(store)
        .objects_dir
        .join(&hash[..2]);
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join(&hash), bytes).unwrap();
}

fn digest_of(bytes: &[u8]) -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(bytes))
}

/// The entry the plan writes at `path`: a link, or (see `files_on_windows`)
/// a regular file read from the scenario's blob store.
fn written_entry(root: &Path, path: &str) -> ManifestEntry {
    if blob_store(root).exists() {
        ManifestEntry::File {
            path: path.into(),
            digest: digest_of(WRITTEN_BODY),
            size: WRITTEN_BODY.len() as u64,
            mode: None,
        }
    } else {
        ManifestEntry::Link {
            path: path.into(),
            target: "../elsewhere".into(),
        }
    }
}

/// Is the entry the plan writes at `path` there, as planned?
fn written_as_planned(root: &Path, path: &str) -> Result<(), String> {
    if blob_store(root).exists() {
        return match std::fs::read(root.join(path)) {
            Ok(bytes) if bytes == WRITTEN_BODY => Ok(()),
            other => Err(format!(
                "{path} should hold the written bytes, got {other:?}"
            )),
        };
    }
    match std::fs::read_link(root.join(path)) {
        Ok(target) if target.to_str() == Some("../elsewhere") => Ok(()),
        other => Err(format!("{path} should be the written link, got {other:?}")),
    }
}

fn authority(root: &Path) -> LiveTreeAuthority {
    let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
    LiveTreeAuthority::from_rooted(rooted, root).unwrap()
}

/// The scenario plan shapes. Links need no blob store, so the recovery
/// children can complete without one (where the written entries are files,
/// `files_on_windows`, they read the scenario's); the TWO-LINK variant gives the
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

fn make_plan(root: &Path, kind: PlanKind) -> RestorePlan {
    let delete_paths = match kind {
        PlanKind::TwoDeletes => vec!["doomed.txt".to_string(), "doomed2.txt".to_string()],
        PlanKind::TwoHusks => vec!["empty-a/f.txt".to_string(), "empty-b/f.txt".to_string()],
        _ => vec!["doomed.txt".to_string()],
    };
    let entries = match kind {
        PlanKind::TwoLinks => vec![
            written_entry(root, "link1.txt"),
            written_entry(root, "link2.txt"),
        ],
        _ => vec![written_entry(root, "link.txt")],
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
        current_ignore: Default::default(),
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
    // ...AND IT RECOVERS: a fresh process supersedes the record with its own
    // rescue, and the record keeps the ORIGINAL rescue reference.
    assert_eq!(spawn("--restore-recover-probe", &t.0, &control, None), 0);
    recovered_final_tree(&t.0, &control, PlanKind::Single)?;
    proven()
        .lock()
        .unwrap()
        .push("restore:rescued-nothing-deleted".to_string());
    Ok(())
}

/// The rescue that was skipped because the directory held nothing is a
/// reference like any other to the executor: a kill after it leaves an intent
/// that names it, and the recovery keeps it as the record's origin while
/// taking a rescue of its own.
fn nothing_to_rescue_survives_a_kill_and_a_recovery() -> Result<(), String> {
    let (t, control) = scenario("nothing-to-rescue");
    // Pre-intent rescue coverage checks existing targets against the rescue
    // table before recording the intent. Start empty, then edit the tree while
    // the restore is interrupted so recovery must capture the new bytes.
    std::fs::remove_file(t.0.join("doomed.txt")).unwrap();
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
    std::fs::write(t.0.join("doomed.txt"), b"edited after the interruption").unwrap();
    // The recovery child exits 3 unless it took its own rescue.
    assert_eq!(
        spawn("--restore-recover-probe-nothing", &t.0, &control, None),
        0
    );
    match inspect_intent(&control).unwrap() {
        RestoreInspection::Complete(intent) => {
            if intent.rescue_ref != checkpoint_reconcile::NOTHING_TO_RESCUE {
                return Err(format!("sentinel lost on recovery: {}", intent.rescue_ref));
            }
        }
        other => return Err(format!("expected a complete intent, got {other:?}")),
    }
    if t.0.join("doomed.txt").exists() {
        return Err("recovery did not finish the deletes".into());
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
    // RECOVERY: the superseding run finishes the SECOND delete too.
    assert_eq!(
        spawn("--restore-recover-probe-two", &t.0, &control, None),
        0
    );
    if t.0.join("doomed2.txt").exists() {
        return Err("recovery must finish the interrupted delete pass".into());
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
    // RECOVERY: the superseding run drives the write pass to completion.
    assert_eq!(spawn("--restore-recover-probe", &t.0, &control, None), 0);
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
    files_on_windows(&t);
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
    written_as_planned(&t.0, "link1.txt").map_err(|e| format!("first write: {e}"))?;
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
    // RECOVERY: the superseding run finishes the SECOND write too.
    assert_eq!(
        spawn("--restore-recover-probe-links", &t.0, &control, None),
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
    files_on_windows(&t);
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
    written_as_planned(&t.0, "link.txt")
        .map_err(|e| format!("all writes should have landed: {e}"))?;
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
    // RECOVERY: the superseding run runs husks + finalize to completion.
    assert_eq!(spawn("--restore-recover-probe", &t.0, &control, None), 0);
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
    files_on_windows(&t);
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
    written_as_planned(&t.0, "link.txt").map_err(|e| format!("writes should have landed: {e}"))?;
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
    // RECOVERY: the superseding run finds nothing left but to finish.
    assert_eq!(
        spawn("--restore-recover-probe-husks", &t.0, &control, None),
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
    files_on_windows(&t);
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
    // RECOVERY: the superseding run removes the SECOND husk too and completes.
    assert_eq!(
        spawn("--restore-recover-probe-husks", &t.0, &control, None),
        0
    );
    if t.0.join("empty-b").exists() {
        return Err("recovery must finish the interrupted husk pass".into());
    }
    recovered_final_tree(&t.0, &control, PlanKind::TwoHusks)?;
    proven()
        .lock()
        .unwrap()
        .push("restore:mid-husk".to_string());
    Ok(())
}

/// The shared post-recovery end state: every planned effect landed, the
/// intent reads COMPLETE with the ORIGINAL rescue ref and the recovery's own
/// rescue listed beside it, and it no longer blocks a future restore.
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
        written_as_planned(root, link)?;
    }
    match inspect_intent(control).unwrap() {
        RestoreInspection::Complete(intent) => {
            if intent.rescue_ref != RESCUE_REF {
                return Err(format!("original rescue ref lost: {}", intent.rescue_ref));
            }
            if intent.finished_at.is_none() {
                return Err("complete intent has no finished_at".into());
            }
            let later: Vec<String> = intent
                .lineage
                .map(|l| l.later_rescues.into_iter().map(|r| r.rescue_ref).collect())
                .unwrap_or_default();
            if later != [RECOVERY_RESCUE_REF] {
                return Err(format!(
                    "the recovery's own rescue is not listed: {later:?}"
                ));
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

fn run_executor(root: &Path, control: &Path, kind: PlanKind, recover: bool) {
    run_executor_as(root, control, kind, recover, false)
}

/// A FIRST run records what it is for (so the record can be superseded); a
/// RECOVERY run supersedes the record it finds, exactly as `--continue`
/// does: fresh consent, its own rescue, the record's origin kept.
fn run_executor_as(
    root: &Path,
    control: &Path,
    kind: PlanKind,
    recover: bool,
    nothing_to_rescue: bool,
) {
    let auth = authority(root);
    let plan = make_plan(root, kind);
    let token = confirm_plan(&auth, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
    let ctx = if recover {
        let prior = match inspect_intent(control).unwrap() {
            RestoreInspection::Incomplete(prior) => *prior,
            other => {
                eprintln!("FAILED: recovery found no interrupted record: {other:?}");
                std::process::exit(5);
            }
        };
        RestoreContext {
            target: None,
            supersede: Some(prior),
        }
    } else {
        RestoreContext {
            target: Some(RestoreTarget {
                verb: VERB_RESTORE_FILES.to_string(),
                target_id: "1".repeat(64),
                target_head: None,
                target_ref: "main".to_string(),
                scope: None,
                resolved_scope: None,
            }),
            supersede: None,
        }
    };
    let access = FixtureControl::new(control);
    let args = access.args(false);
    let sink = FakeRescue {
        ref_: if recover {
            RECOVERY_RESCUE_REF
        } else {
            RESCUE_REF
        },
        // A recovery takes a real rescue of the tree it finds.
        nothing_to_rescue: nothing_to_rescue && !recover,
    };
    let blobs = blob_store(root)
        .exists()
        .then(|| checkpoint_cas::BlobReader::new(&checkpoint_format::layout(blob_store(root))));
    match execute_restore_with::<FakeRescue>(
        &auth,
        &plan,
        &args,
        Some(&token),
        Some(&sink),
        blobs.as_ref(),
        None,
        DEFAULT_DELETE_THRESHOLDS,
        &ctx,
    ) {
        Ok(outcome) => {
            if recover && outcome.rescue_ref.as_deref() != Some(RECOVERY_RESCUE_REF) {
                eprintln!("FAILED: the recovery did not take its own rescue");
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
    // SIGKILL, not abort(): no crash reporter that a holder scan running
    // beside this suite could not inspect.
    checkpoint_format::seam::set_crash_death(checkpoint_fs::process::die_without_core);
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
            "--restore-recover-probe-nothing" => {
                run_executor_as(root, control, PlanKind::Single, true, true)
            }
            "--restore-recover-probe" => run_executor(root, control, PlanKind::Single, true),
            "--restore-recover-probe-two" => {
                run_executor(root, control, PlanKind::TwoDeletes, true)
            }
            "--restore-recover-probe-links" => {
                run_executor(root, control, PlanKind::TwoLinks, true)
            }
            "--restore-recover-probe-husks" => {
                run_executor(root, control, PlanKind::TwoHusks, true)
            }
            "--restore-crash-probe-abort-dir" => {
                abort_dir::run_abort_dir_executor(root, control, false)
            }
            "--restore-recover-probe-abort-dir" => {
                abort_dir::run_abort_dir_executor(root, control, true)
            }
            _ => {}
        }
        return;
    }

    let cases: Vec<CrashCase> = vec![
        (
            "a skipped rescue (nothing to rescue) survives a kill AND a recovery",
            nothing_to_rescue_survives_a_kill_and_a_recovery,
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
            "seam abort-dir-removed kills AND recovers",
            abort_dir::seam_abort_dir_removed_stops_between_blocking_rmdirs,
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
            #[cfg(target_os = "macos")]
            Ok(()) => println!("{name}: ok"),
            #[cfg(not(target_os = "macos"))]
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
