//! Crash-seam post-mortem suite (harness = false: this binary is also the
//! crash child). Protocol:
//! arming needs BOTH `CHECKPOINT_ALLOW_CRASH_POINTS=1`
//! and `CHECKPOINT_CRASH_AT=<name>`; the seam announces on stdout and dies
//! without destructors. Each case spawns THIS executable as the probe, lets
//! it die at the named seam, then asserts post-mortem invariants over the
//! store it left behind.
//!
//! Post-mortem laws pinned here:
//! - seam `save:manifests-written-record-unwritten`: complete manifests in
//!   the CAS, NO record anywhere;
//! - seam `save:record-written-head-unmoved`: a complete record (both hashes
//!   verify through checkpoint-history's reader), manifests intact;
//! - orphans of either death are confined to `tmp/`;
//! - an armed name WITHOUT the allow flag is a no-op — production does not
//!   honour the seam;
//! - publication boundary seams (`save:staging-created`,
//!   `save:staged-synced`, `save:parent-created`, `save:promoted`,
//!   `save:dest-synced`): one kill proof each, with post-mortem state
//!   asserted by INDEPENDENTLY REOPENING the store through read-side readers
//!   only (checkpoint-history / checkpoint-cas — never the write path that
//!   died);
//! - EXHAUSTIVE COVERAGE LAW:
//!   every name in `checkpoint_store::seam::CRASH_POINTS` is covered by
//!   exactly one proof, and an unarmed production run of every declared name
//!   fires nothing. The final case cross-checks this suite against the
//!   declared list itself.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_cas::BlobReader;
use checkpoint_format::{layout, sha256_hex, ContentHash, JsonObject};
use checkpoint_history::records::RecordStoreReader;
use checkpoint_store::{init_store, save_prefix, SaveArgs};

/// Fixed clock for every probe run.
const FIXED_MS: u64 = 1_787_000_000_000;

/// The fixed payload the publish probe writes; the parent recomputes its
/// sha256 address independently to know where the object must land.
const PAYLOAD: &[u8] = b"h4-boundary-kill-proof-payload";

fn files_payload() -> checkpoint_format::JsonValue {
    use checkpoint_format::{JsonObject, JsonValue};
    JsonValue::Object(JsonObject::from([(
        "entries",
        JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from("a.txt")),
            ("kind", JsonValue::from("link")),
            ("target", JsonValue::from("to")),
        ]))]),
    )]))
}

fn state_payload() -> checkpoint_format::JsonValue {
    use checkpoint_format::{JsonObject, JsonValue};
    JsonValue::Object(JsonObject::from([("revision", JsonValue::Int(1))]))
}

fn probe_args() -> SaveArgs<'static> {
    SaveArgs::new(
        vec![
            ("files".into(), files_payload()),
            ("state".into(), state_payload()),
        ],
        "2026-08-17T20:53:20.000Z",
    )
}

/// The crash child: init a store at `$2` and run one save prefix. When the
/// seam is armed this never returns normally — `crash_point` kills.
fn probe(root: &Path) {
    let outcome = match init_store(root, "proj", "root", || FIXED_MS) {
        Ok(outcome) => outcome,
        Err(err) => {
            eprintln!("probe init failed: {err}");
            std::process::exit(2);
        }
    };
    if let Err(err) = save_prefix(outcome.store.publisher(), "proj", "root", &probe_args()) {
        eprintln!("probe save failed: {err}");
        std::process::exit(3);
    }
    // Unarmed path falls out here with a complete store.
}

/// The boundary crash child: init UNARMED, then perform exactly ONE object
/// publication. The armed env (inherited from the spawner) can therefore only
/// fire inside `publish_bytes` — never during bootstrap's own config write —
/// so each death isolates precisely one publication lifecycle.
fn publish_probe(root: &Path) {
    let outcome = match init_store(root, "proj", "root", || FIXED_MS) {
        Ok(outcome) => outcome,
        Err(err) => {
            eprintln!("publish probe init failed: {err}");
            std::process::exit(2);
        }
    };
    if let Err(err) = outcome.store.publisher().publish_bytes("blob", PAYLOAD) {
        eprintln!("publish probe failed: {err}");
        std::process::exit(3);
    }
    // Unarmed path falls out here with the object published.
}

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-store-crash-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        TempRoot(path)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

/// Spawn this same executable as the probe against `root` with `env`, and
/// hand back (status, stdout).
fn run_probe(root: &Path, envs: &[(&str, &str)]) -> (std::process::ExitStatus, String) {
    let exe = std::env::current_exe().expect("current test executable");
    let output = Command::new(exe)
        .arg("--crash-probe")
        .arg(root)
        .envs(envs.to_vec())
        .output()
        .expect("spawn probe");
    (
        output.status,
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

/// [`run_probe`] for the boundary child: init unarmed, then one
/// `publish_bytes` under the spawner's arming env.
fn run_publish_probe(root: &Path, envs: &[(&str, &str)]) -> (std::process::ExitStatus, String) {
    let exe = std::env::current_exe().expect("current test executable");
    let output = Command::new(exe)
        .arg("--publish-probe")
        .arg(root)
        .envs(envs.to_vec())
        .output()
        .expect("spawn publish probe");
    (
        output.status,
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

/// Assert the probe died by SIGKILL (a real process death, no unwinding, no
/// destructors) with the synchronous announce marker as its last stdout.
/// THE EXECUTED-COVERAGE REGISTRY: a seam name
/// enters here ONLY through [`assert_killed_at`] — the point where this suite
/// has asserted BOTH the child's death AND the synchronous announcement.
/// Constants, comments, setup code, and unused branches cannot register.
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
            Some(9), // SIGKILL
            "probe must die by SIGKILL at {seam}, got {status}"
        );
    }
    assert_eq!(
        stdout.trim(),
        format!("CRASH-POINT {seam}"),
        "the synchronous announce marker must be the last stdout"
    );
    PROVEN.lock().unwrap().push(seam.to_string());
}

static PROVEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The seams THIS suite kill-proves (its declared slice of CRASH_POINTS).
const LOCAL_PROVEN_SLICE: &[&str] = &[
    "save:manifests-written-record-unwritten",
    "save:record-written-head-unmoved",
    "save:staging-created",
    "save:staged-synced",
    "save:parent-created",
    "save:promoted",
    "save:dest-synced",
];

/// The address PAYLOAD must occupy: `objects/<hh>/<sha256>` (the hex digest
/// plus its on-disk path).
fn expected_address(root: &Path) -> (String, PathBuf) {
    let hash = sha256_hex(PAYLOAD);
    let shard = hash[..2].to_string();
    (hash.clone(), root.join(format!("objects/{shard}/{hash}")))
}

/// Recursively collect `.tmp` names NOT under `<root>/tmp/`.
fn staging_orphans_outside_tmp(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, tmp_root: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, tmp_root, out);
            } else if path.extension().is_some_and(|ext| ext == "tmp")
                && !path.starts_with(tmp_root)
            {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, &root.join("tmp"), &mut out);
    out
}

/// Every regular file under `dir` (recursive), as file names.
fn all_files_under(dir: &Path) -> Vec<String> {
    fn walk(dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, &mut out);
    out
}

/// Seam 1 post-mortem: complete manifests + NO record + clean tmp/.
fn seam_manifests_written_record_unwritten() -> Result<(), String> {
    let root = TempRoot::new("seam1");
    let (status, stdout) = run_probe(
        &root.0,
        &[
            ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
            (
                "CHECKPOINT_CRASH_AT",
                "save:manifests-written-record-unwritten",
            ),
        ],
    );
    assert_killed_at("save:manifests-written-record-unwritten", status, &stdout);

    // Complete manifests: exactly the two lane blobs, in one pack.
    assert_eq!(packed(&root.0), 2, "manifests complete");

    // NO record: records/ exists but holds nothing.
    let records_dir = root.0.join("records");
    assert!(records_dir.is_dir(), "records dir created at init");
    assert!(
        std::fs::read_dir(&records_dir).unwrap().next().is_none(),
        "no record may exist before the record write"
    );

    // Orphans confined to tmp/: nothing staged leaked elsewhere.
    assert!(
        staging_orphans_outside_tmp(&root.0).is_empty(),
        "no .tmp outside tmp/"
    );

    Ok(())
}

/// How many objects the one pack of the store holds.
fn packed(root: &Path) -> usize {
    assert_eq!(all_files_under(&root.join("objects")).len(), 1);
    let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout::layout(root));
    let packs = blobs.pack_set().unwrap();
    packs.packs()[0].index.entries.len()
}

/// Seam 2 post-mortem: a complete, hash-verifying record; manifests intact;
/// heads untouched (the save prefix stops before head movement).
fn seam_record_written_head_unmoved() -> Result<(), String> {
    use checkpoint_history::records::RecordStoreReader;

    let root = TempRoot::new("seam2");
    let (status, stdout) = run_probe(
        &root.0,
        &[
            ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
            ("CHECKPOINT_CRASH_AT", "save:record-written-head-unmoved"),
        ],
    );
    assert_killed_at("save:record-written-head-unmoved", status, &stdout);

    // Exactly ONE record was durably written.
    let records_dir = root.0.join("records");
    let record_files = all_files_under(&records_dir);
    assert_eq!(
        record_files.len(),
        1,
        "exactly one record: {record_files:?}"
    );

    // The record is COMPLETE: history's read-pure reader decodes and
    // verifies BOTH hashes (id + integrity) on the way in.
    let reader = RecordStoreReader::new(&records_dir);
    let ids = reader.list_ids().map_err(|e| format!("list_ids: {e}"))?;
    assert_eq!(ids.len(), 1);
    let id = checkpoint_format::RecordId::new(ids.into_iter().next().unwrap())
        .map_err(|e| e.to_string())?;
    let record = reader.read(&id).map_err(|e| format!("read: {e}"))?;
    assert_eq!(record.lanes().map(JsonObject::len), Some(2));
    assert_eq!(record.parents(), Some(&[][..]));

    // Manifests survived beside it.
    assert_eq!(packed(&root.0), 2);

    // No head moved — the save prefix never reaches heads.
    let heads_dir = root.0.join("heads");
    assert!(heads_dir.is_dir());
    assert!(std::fs::read_dir(&heads_dir).unwrap().next().is_none());

    // Orphans confined to tmp/.
    assert!(staging_orphans_outside_tmp(&root.0).is_empty());

    Ok(())
}

/// The gate law: CHECKPOINT_CRASH_AT alone is inert. Production does not
/// honour the seam without the explicit allow flag.
fn unarmed_flag_runs_to_completion() -> Result<(), String> {
    let root = TempRoot::new("unarmed");
    let (status, stdout) = run_probe(
        &root.0,
        &[("CHECKPOINT_CRASH_AT", "save:record-written-head-unmoved")],
    );
    assert!(status.success(), "unarmed probe must complete: {status}");
    assert!(
        !stdout.contains("CRASH-POINT"),
        "no announce without arming"
    );

    // And the full prefix really ran: one record, readable.
    let reader = checkpoint_history::records::RecordStoreReader::new(root.0.join("records"));
    let ids = reader.list_ids().map_err(|e| e.to_string())?;
    assert_eq!(ids.len(), 1, "the save completed despite the armed name");
    Ok(())
}

// ---------------------------------------------------------------------------
// Hardening boundary seams — one kill proof per declared name.
//
// Each proof spawns the boundary child (init UNARMED, then exactly ONE
// `publish_bytes`), lets it die at the named seam, then INDEPENDENTLY
// REOPENS the store through read-side readers only
// (`checkpoint-cas` BlobReader / `checkpoint-history` RecordStoreReader)
// plus an idempotent `init_store`. The write path that died is never asked
// to vouch for its own wreckage.
// ---------------------------------------------------------------------------

/// Every regular file anywhere under `objects/` must hash to the address it
/// sits at: NO torn/partial object may exist after any death.
fn assert_no_partial_objects(root: &Path) {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(path);
            }
        }
    }
    let mut objects = Vec::new();
    walk(&root.join("objects"), &mut objects);
    for object in objects {
        let bytes = std::fs::read(&object).unwrap();
        let name = object.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(
            sha256_hex(&bytes),
            name,
            "partial/torn object survived a crash at {object:?}"
        );
    }
}

/// Entry names inside `<root>/tmp/`.
fn tmp_entries(root: &Path) -> Vec<String> {
    std::fs::read_dir(root.join("tmp"))
        .expect("tmp/ exists on any initialized store")
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect()
}

/// Independent reopen: init succeeds IDEMPOTENTLY (the pre-arm store.json is
/// intact and valid; nothing needed repairing), the CAS reader answers about
/// `hash`, and no record exists.
fn reopen_clean(root: &Path, tag: &str, expect_object: Option<&[u8]>) -> Result<(), String> {
    let reopened = init_store(root, "proj", "root", || FIXED_MS)
        .map_err(|e| format!("{tag}: reopen refused: {e}"))?;
    assert!(
        !reopened.created,
        "{tag}: reopen must not rewrite a healthy config"
    );

    let paths = layout(root);
    let blobs = BlobReader::new(&paths);
    let (hash_hex, _) = expected_address(root);
    let hash = ContentHash::new(hash_hex).map_err(|e| format!("{tag}: {e}"))?;
    match expect_object {
        None => {
            assert!(
                !blobs.has(&hash).map_err(|e| format!("{tag}: has: {e}"))?,
                "{tag}: destination must be ABSENT"
            );
        }
        Some(bytes) => {
            assert!(
                blobs.has(&hash).map_err(|e| format!("{tag}: has: {e}"))?,
                "{tag}: object missing from its address"
            );
            let stored = blobs.read_bytes(&hash).map_err(|e| format!("{tag}: {e}"))?;
            assert_eq!(stored, bytes, "{tag}: bytes at the address are exact");
            assert_eq!(
                blobs.size(&hash).map_err(|e| format!("{tag}: {e}"))?,
                PAYLOAD.len() as u64,
                "{tag}: reader-reported size exact"
            );
        }
    }

    // The probe never reached the record write.
    let records = RecordStoreReader::new(&paths.records_dir);
    let ids = records.list_ids().map_err(|e| format!("{tag}: {e}"))?;
    assert!(ids.is_empty(), "{tag}: unexpected records {ids:?}");
    Ok(())
}

/// Shared post-mortem for death BEFORE promotion (staging-created /
/// staged-synced / parent-created): destination absent, zero partial objects
/// anywhere, exactly one staging orphan and it sits in tmp/, store reopens
/// clean.
fn boundary_death_before_promotion(seam: &'static str) -> Result<(), String> {
    let root = TempRoot::new(seam.rsplit(':').next().unwrap_or(seam));
    let (status, stdout) = run_publish_probe(
        &root.0,
        &[
            ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
            ("CHECKPOINT_CRASH_AT", seam),
        ],
    );
    assert_killed_at(seam, status, &stdout);

    let (_, address) = expected_address(&root.0);
    assert!(!address.exists(), "{seam}: destination must be ABSENT");

    assert_no_partial_objects(&root.0);

    // Death happened AFTER the exclusive create: exactly one orphan, and it
    // is confined to tmp/ (the abort ran no destructors, so nothing swept it;
    // tmp/ is where GC sweeps orphans).
    assert!(
        staging_orphans_outside_tmp(&root.0).is_empty(),
        "{seam}: staging leaked outside tmp/"
    );
    let tmp = tmp_entries(&root.0);
    assert_eq!(
        tmp.len(),
        1,
        "{seam}: exactly one staging orphan in tmp/, got {tmp:?}"
    );
    assert!(tmp[0].ends_with(".tmp"), "{seam}: orphan shape {tmp:?}");

    reopen_clean(&root.0, seam, None)
}

/// save:promoted — death AFTER the rename, BEFORE the destination-dir fsync.
///
/// RENAME ATOMICITY: POSIX rename(2) publishes whole-or-nothing, so the
/// object is fully present and byte-verifiable even though the process died
/// between rename and dir-sync. DURABILITY vs ATOMICITY distinction: this
/// proof pins ATOMICITY (bytes whole at their address at reopen); the
/// durability of that entry against power loss is what `save:dest-synced`
/// exists to have run — here the barrier may not yet have executed, which is
/// precisely why the two seams are separate authorities.
fn seam_promoted() -> Result<(), String> {
    let seam = "save:promoted";
    let root = TempRoot::new("promoted");
    let (status, stdout) = run_publish_probe(
        &root.0,
        &[
            ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
            ("CHECKPOINT_CRASH_AT", seam),
        ],
    );
    assert_killed_at(seam, status, &stdout);

    // Whole bytes at their address, verified by the READ-SIDE reader.
    reopen_clean(&root.0, seam, Some(PAYLOAD))?;

    // tmp/ holds NOTHING: the rename CONSUMED the staging name (it now lives
    // at its destination), so the aborted process's unswept-Drop is harmless.
    // Documented behavior: no sweep-on-reopen is required or performed —
    // there is simply nothing left in tmp/.
    let tmp = tmp_entries(&root.0);
    assert!(tmp.is_empty(), "{seam}: tmp must be empty, got {tmp:?}");

    // And still no partials anywhere.
    assert_no_partial_objects(&root.0);
    Ok(())
}

/// save:dest-synced — death after the destination-directory fsync.
///
/// INDISTINGUISHABLE FROM FULL SUCCESS at reopen: the fsync barrier had run,
/// so every observable of a completed publish holds. Durability-vs-atomicity:
/// `save:promoted` proved the rename's atomicity; this seam proves the
/// durability barrier was crossed BEFORE the caller ever learned anything —
/// a death here loses only the receipt, never the published bytes' future.
fn seam_dest_synced() -> Result<(), String> {
    let seam = "save:dest-synced";
    let root = TempRoot::new("dest-synced");
    let (status, stdout) = run_publish_probe(
        &root.0,
        &[
            ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
            ("CHECKPOINT_CRASH_AT", seam),
        ],
    );
    assert_killed_at(seam, status, &stdout);

    reopen_clean(&root.0, seam, Some(PAYLOAD))?;

    let tmp = tmp_entries(&root.0);
    assert!(tmp.is_empty(), "{seam}: tmp must be empty, got {tmp:?}");
    assert_no_partial_objects(&root.0);
    Ok(())
}

/// A publish that DEDUPS onto an object an earlier process wrote must still
/// cross the shard directory barrier: that process may have died between its
/// rename and the directory fsync, and the caller is about to name the object
/// in a manifest. The barrier is the `save:dest-synced` seam, so an armed
/// second publish of the same bytes must die there. (Not registered in
/// PROVEN: `seam_dest_synced` already proves the name for a first publish.)
fn dedup_publish_crosses_the_directory_barrier() -> Result<(), String> {
    let seam = "save:dest-synced";
    let root = TempRoot::new("dedup-barrier");
    let (status, _) = run_publish_probe(&root.0, &[]);
    assert!(status.success(), "first publish: {status}");
    let (status, stdout) = run_publish_probe(
        &root.0,
        &[
            ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
            ("CHECKPOINT_CRASH_AT", seam),
        ],
    );
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            status.signal(),
            Some(9),
            "a dedup publish must cross the directory barrier, got {status}"
        );
    }
    #[cfg(not(unix))]
    let _ = status;
    assert_eq!(stdout.trim(), format!("CRASH-POINT {seam}"));
    Ok(())
}

/// PRODUCTION LAW over every declared name: armed WITHOUT the allow flag,
/// the boundary child runs to full completion and announces nothing. A seam
/// that fires in production would abort honest publishes.
fn unarmed_production_fires_no_seam() -> Result<(), String> {
    for seam in checkpoint_store::seam::CRASH_POINTS {
        let root = TempRoot::new("unarmed-boundary");
        let (status, stdout) = run_publish_probe(&root.0, &[("CHECKPOINT_CRASH_AT", seam)]);
        assert!(
            status.success(),
            "unarmed run must complete for {seam}: {status}"
        );
        assert!(
            !stdout.contains("CRASH-POINT"),
            "{seam}: no announce without arming"
        );
        reopen_clean(&root.0, seam, Some(PAYLOAD))?;
    }
    Ok(())
}

/// THE EXHAUSTIVE COVERAGE LAWS (no source
/// scanning, which counted comments/constants/unused branches as proof):
///
/// 1. EXECUTED == DECLARED SLICE: every name this suite registered through
///    `assert_killed_at` must equal LOCAL_PROVEN_SLICE exactly. Deleting a
///    kill invocation while leaving its constant or comment FAILS HERE.
/// 2. PARTITION: the three suites' slices are pairwise disjoint and their
///    union is exactly `seam::CRASH_POINTS` — this suite's slice, the verb
///    suite's `VERB_CRASH_POINTS` (whose executed registrations are proven
///    in ITS OWN binary against the same list), and the conformance heal
///    lane's single seam (executed-registered in g3_crash_heal.rs). A name
///    registered nowhere breaks the union; a name proven twice breaks
///    disjointness; the spec's "exactly one suite per seam" is mechanical.
fn declared_seams_exactly_covered() -> Result<(), String> {
    // Law 1: executed == declared slice.
    let mut executed = PROVEN.lock().unwrap().clone();
    executed.sort();
    let mut local: Vec<String> = LOCAL_PROVEN_SLICE.iter().map(|s| s.to_string()).collect();
    local.sort();
    assert_eq!(
        executed, local,
        "this suite's EXECUTED kill proofs must equal its declared slice"
    );

    // Law 2: partition across suites.
    let mut all: Vec<String> = LOCAL_PROVEN_SLICE.iter().map(|s| s.to_string()).collect();
    all.extend(
        checkpoint_store::VERB_CRASH_POINTS
            .iter()
            .map(|s| s.to_string()),
    );
    all.push(checkpoint_store::JOURNAL_HEAL_CRASH_POINT.to_string());
    // The materializer's phase seams are proven in checkpoint-restore's
    // own kill suite; their names are declared here so the union over
    // suites still equals the registry exactly.
    all.extend(
        checkpoint_store::seam::RESTORE_CRASH_POINTS
            .iter()
            .map(|s| s.to_string()),
    );
    // The composition order-law seam is proven in checkpoint-verbs' kill
    // suite (crash_seams_load.rs); declared here so the union over suites
    // still equals the registry exactly.
    all.extend(
        checkpoint_store::seam::LOAD_CRASH_POINTS
            .iter()
            .map(|s| s.to_string()),
    );
    // The batched-durability barriers are proven by crash_seams_batch.rs.
    all.extend(
        checkpoint_store::seam::BATCH_CRASH_POINTS
            .iter()
            .map(|s| s.to_string()),
    );
    // checkpoint-cli/tests/action.rs kills the CLI during publication and after apply.
    all.push("action:receipt-staged".to_string());
    all.push("action:applied-receipt-pending".to_string());
    // The pack write and merge windows are proven by crash_seams_packs.rs.
    all.extend(
        checkpoint_store::seam::PACK_CRASH_POINTS
            .iter()
            .map(|s| s.to_string()),
    );
    // `ws save` and `ws reclaim` windows are proven by checkpoint-cli's
    // ws_reclaim_crash.rs through the compiled binary.
    all.extend(
        checkpoint_store::seam::WS_CRASH_POINTS
            .iter()
            .map(|s| s.to_string()),
    );
    // `ws adopt` windows are proven by checkpoint-cli's ws_adopt_crash.rs
    // through the compiled binary.
    all.extend(
        checkpoint_store::seam::WS_ADOPT_CRASH_POINTS
            .iter()
            .map(|s| s.to_string()),
    );
    // `protect`'s are proven by checkpoint-cli's protect_crash.rs.
    all.extend(
        checkpoint_store::seam::PROTECT_CRASH_POINTS
            .iter()
            .map(|s| s.to_string()),
    );
    // `ws forget`'s are proven by checkpoint-cli's
    // ws_copied_project/forget.rs through the
    // compiled binary.
    all.extend(
        checkpoint_store::seam::WS_FORGET_CRASH_POINTS
            .iter()
            .map(|s| s.to_string()),
    );
    // A stale reclaim's own windows are proven by checkpoint-cli's
    // ws_stale_crash.rs through the compiled binary.
    all.extend(
        checkpoint_store::seam::WS_STALE_CRASH_POINTS
            .iter()
            .map(|s| s.to_string()),
    );
    // `ws restore` windows are proven by checkpoint-cli's ws_restore_crash.rs
    // through the compiled binary.
    all.extend(
        checkpoint_store::seam::WS_RESTORE_CRASH_POINTS
            .iter()
            .map(|s| s.to_string()),
    );
    // `ws new` windows are proven by checkpoint-cli's ws_new_crash.rs
    // through the compiled binary.
    all.extend(
        checkpoint_store::seam::WS_NEW_CRASH_POINTS
            .iter()
            .map(|s| s.to_string()),
    );
    // `ws new --abandon`'s on Windows are proven by checkpoint-cli's
    // ws_new_windows.rs through the compiled binary.
    all.extend(
        checkpoint_store::seam::WS_NEW_ABANDON_CRASH_POINTS
            .iter()
            .map(|s| s.to_string()),
    );
    // `ws new --recycle` windows are proven by checkpoint-cli's
    // ws_recycle_crash.rs through the compiled binary.
    all.extend(
        checkpoint_store::seam::WS_RECYCLE_CRASH_POINTS
            .iter()
            .map(|s| s.to_string()),
    );
    // `ckpt materialize` windows are proven by checkpoint-cli's
    // materialize_crash.rs through the compiled binary.
    all.extend(
        checkpoint_store::seam::FRESH_TREE_CRASH_POINTS
            .iter()
            .map(|s| s.to_string()),
    );
    // `ckpt upgrade`'s windows are proven by checkpoint-cli's upgrade_crash.rs
    // through the compiled binary.
    all.extend(
        checkpoint_store::seam::UPGRADE_CRASH_POINTS
            .iter()
            .map(|s| s.to_string()),
    );
    // GC's four irreversible windows are proven by the dedicated
    // store GC crash suite.
    all.extend(
        checkpoint_store::GC_CRASH_POINTS
            .iter()
            .map(|s| s.to_string()),
    );
    let total = all.len();
    all.sort_unstable();
    all.dedup();
    assert_eq!(
        all.len(),
        total,
        "suites' seam slices overlap — each seam must be proven in EXACTLY one suite"
    );

    let mut declared: Vec<String> = checkpoint_store::seam::CRASH_POINTS
        .iter()
        .map(|name| name.to_string())
        .collect();
    declared.sort();
    assert_eq!(
        all, declared,
        "suite slices must union to EXACTLY the registered CRASH_POINTS"
    );
    Ok(())
}

fn main() {
    // SIGKILL, not abort(): no crash reporter that a holder scan running
    // beside this suite could not inspect.
    checkpoint_format::seam::set_crash_death(checkpoint_fs::process::die_without_core);
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 3 && args[1] == "--crash-probe" {
        probe(Path::new(&args[2]));
        return;
    }
    if args.len() >= 3 && args[1] == "--publish-probe" {
        publish_probe(Path::new(&args[2]));
        return;
    }

    type CrashCase = (&'static str, fn() -> Result<(), String>);
    let cases: Vec<CrashCase> = vec![
        (
            "seam1 manifests-written-record-unwritten",
            seam_manifests_written_record_unwritten,
        ),
        (
            "seam2 record-written-head-unmoved",
            seam_record_written_head_unmoved,
        ),
        ("seam3 staging-created (death before promotion)", || {
            boundary_death_before_promotion("save:staging-created")
        }),
        ("seam4 staged-synced (death before promotion)", || {
            boundary_death_before_promotion("save:staged-synced")
        }),
        ("seam5 parent-created (death before promotion)", || {
            boundary_death_before_promotion("save:parent-created")
        }),
        ("seam6 promoted (rename atomicity)", seam_promoted),
        (
            "seam7 dest-synced (durability barrier crossed)",
            seam_dest_synced,
        ),
        (
            "dedup publish crosses the directory barrier",
            dedup_publish_crosses_the_directory_barrier,
        ),
        (
            "unarmed flag runs to completion",
            unarmed_flag_runs_to_completion,
        ),
        (
            "unarmed production fires no seam of any declared name",
            unarmed_production_fires_no_seam,
        ),
        (
            "declared seams exactly covered by proofs",
            declared_seams_exactly_covered,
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
        eprintln!("{failures} crash-seam case(s) failed");
        std::process::exit(1);
    }
}
