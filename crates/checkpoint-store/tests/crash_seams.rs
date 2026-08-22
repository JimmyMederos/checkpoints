//! Crash-seam post-mortem suite (harness = false: this binary is also the
//! crash child). Mirrors the JS torture-harness protocol
//! (`src/crash-points.mjs`): arming needs BOTH `CHECKPOINT_ALLOW_CRASH_POINTS=1`
//! and `CHECKPOINT_CRASH_AT=<name>`; the seam announces on stdout and aborts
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
//!   honour the seam.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_format::JsonObject;
use checkpoint_store::{init_store, save_prefix, SaveArgs};

/// Fixed clock for every probe run.
const FIXED_MS: u64 = 1_787_000_000_000;

fn files_payload() -> checkpoint_format::JsonValue {
    use checkpoint_format::{JsonObject, JsonValue};
    JsonValue::Object(JsonObject::from([(
        "entries",
        JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from("a.txt")),
            ("digest", JsonValue::from("deadbeef")),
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
/// seam is armed this never returns normally — `crash_point` aborts.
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
        let _ = std::fs::remove_dir_all(&self.0);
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
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            status.signal(),
            Some(6), // SIGABRT — a real process death, no unwinding
            "probe must die by abort, got {status}"
        );
    }
    assert_eq!(
        stdout.trim(),
        "CRASH-POINT save:manifests-written-record-unwritten",
        "the synchronous announce marker must be the last stdout"
    );

    // Complete manifests: exactly the two lane blobs sit in objects/.
    let mut object_files = all_files_under(&root.0.join("objects"));
    object_files.sort();
    assert_eq!(
        object_files.len(),
        2,
        "manifests complete: {object_files:?}"
    );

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

/// Seam 2 post-mortem: a complete, hash-verifying record; manifests intact;
/// heads untouched (Gate 2 stops before head movement).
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
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(6), "probe must die by abort");
    }
    assert_eq!(
        stdout.trim(),
        "CRASH-POINT save:record-written-head-unmoved"
    );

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
    assert_eq!(all_files_under(&root.0.join("objects")).len(), 2);

    // No head moved — Gate 2's prefix never reaches heads.
    let heads_dir = root.0.join("heads");
    assert!(heads_dir.is_dir());
    assert!(std::fs::read_dir(&heads_dir).unwrap().next().is_none());

    // Orphans confined to tmp/.
    assert!(staging_orphans_outside_tmp(&root.0).is_empty());

    Ok(())
}

/// The gate law: CHECKPOINT_CRASH_AT alone is inert. Production does not
/// honour the seam without the explicit allow flag (crash-points.mjs header).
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

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 3 && args[1] == "--crash-probe" {
        probe(Path::new(&args[2]));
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
        (
            "unarmed flag runs to completion",
            unarmed_flag_runs_to_completion,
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
