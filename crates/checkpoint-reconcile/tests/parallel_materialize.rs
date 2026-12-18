//! The parallel scratch materializer must be indistinguishable from the
//! sequential one: byte-identical trees, identical per-effect receipts in
//! plan order, and the same stop-on-first-failure report — whatever the
//! thread schedule. Linux-only like the other materializer suites.

#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::{error, sha256_hex, CheckpointError, ContentHash, JsonObject, JsonValue};
use checkpoint_fs::StdRootedDir;
use checkpoint_reconcile::{
    scratch_materialize_parallel, scratch_materialize_with_options, BlobSource, Effect,
    EntryOutcome, MaterializeOptions, MaterializeReport, PlanSummary, ReconcilePlan,
    ScratchMaterializeAuthority,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> TempDir {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "checkpoint-reconcile-par-{}-{}-{label}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

struct MapBlobs(HashMap<String, Vec<u8>>);

impl BlobSource for &MapBlobs {
    fn read_blob(&self, hash: &ContentHash) -> Result<Vec<u8>, CheckpointError> {
        self.0.get(hash.as_str()).cloned().ok_or_else(|| {
            error::refusal(
                "cas/missing-object",
                "object not present in the store",
                JsonObject::from([("hash", JsonValue::Str(hash.as_str().to_string()))]),
            )
        })
    }
}

fn plan(effects: Vec<Effect>) -> ReconcilePlan {
    ReconcilePlan {
        root_id: None,
        root_override: None,
        ignore_patterns: vec![],
        effects,
        conflicts: vec![],
        summary: PlanSummary::default(),
    }
}

/// 240 files over nested directories (varied sizes and modes, some empty),
/// interleaved with links whose parents only the file effects create, plus a
/// standalone chmod — every effect kind the three-pass order has to honor.
fn big_fixture() -> (MapBlobs, Vec<Effect>) {
    let mut blobs = HashMap::new();
    let mut effects = Vec::new();
    for i in 0..240usize {
        let body: Vec<u8> = (0..(i * 37) % 4096)
            .map(|b| ((b + i) % 251) as u8)
            .collect();
        let hash = sha256_hex(&body);
        blobs.insert(hash.clone(), body.clone());
        effects.push(Effect::CreateFile {
            path: format!("d{}/e{}/f{i}.bin", i % 7, i % 5),
            hash: Some(hash),
            size: Some(body.len() as u64),
            mode: Some(if i % 3 == 0 { 0o755 } else { 0o640 }),
        });
        if i % 20 == 0 {
            effects.push(Effect::CreateLink {
                path: format!("d{}/e{}/link{i}", i % 7, i % 5),
                target: format!("f{i}.bin"),
            });
        }
    }
    effects.push(Effect::Chmod {
        path: "d0/e0/f0.bin".to_string(),
        mode: 0o600,
    });
    (MapBlobs(blobs), effects)
}

fn authority(
    temp: &TempDir,
) -> ScratchMaterializeAuthority<checkpoint_fs::backend::std_impl::StdDir> {
    let root = StdRootedDir::open(&temp.0).unwrap();
    ScratchMaterializeAuthority::from_directory(root, "scratch").unwrap()
}

/// (path, kind, bytes-or-target, mode) for every entry, sorted.
fn inventory(root: &Path) -> Vec<(String, char, Vec<u8>, u32)> {
    fn walk(dir: &Path, prefix: &str, out: &mut Vec<(String, char, Vec<u8>, u32)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let rel = format!("{prefix}{}", entry.file_name().to_string_lossy());
            let meta = std::fs::symlink_metadata(entry.path()).unwrap();
            let mode = meta.permissions().mode() & 0o7777;
            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(entry.path()).unwrap();
                out.push((
                    rel,
                    'L',
                    target.to_string_lossy().into_owned().into_bytes(),
                    0,
                ));
            } else if meta.is_dir() {
                out.push((format!("{rel}/"), 'D', vec![], 0));
                walk(&entry.path(), &format!("{rel}/"), out);
            } else {
                out.push((rel, 'F', std::fs::read(entry.path()).unwrap(), mode));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, "", &mut out);
    out.sort();
    out
}

fn receipt(report: &MaterializeReport) -> String {
    format!(
        "{} {:?} {:?}",
        report.scratch, report.completed, report.outcomes
    )
}

#[test]
fn parallel_materialization_matches_sequential_byte_for_byte_and_receipt_for_receipt() {
    let (blobs, effects) = big_fixture();
    let plan = plan(effects);

    let seq_dir = TempDir::new("seq");
    std::fs::create_dir(seq_dir.0.join("scratch")).unwrap();
    let seq = scratch_materialize_with_options(
        &plan,
        &authority(&seq_dir),
        &blobs,
        MaterializeOptions::default(),
    )
    .unwrap();
    assert!(seq.completed, "{:?}", seq.outcomes);

    for threads in [2, 4, 8] {
        let par_dir = TempDir::new("par");
        std::fs::create_dir(par_dir.0.join("scratch")).unwrap();
        let par = scratch_materialize_parallel(
            &plan,
            &authority(&par_dir),
            &blobs,
            MaterializeOptions::default(),
            threads,
        )
        .unwrap();
        assert_eq!(
            receipt(&seq),
            receipt(&par),
            "receipts differ at {threads} threads"
        );
        assert_eq!(
            inventory(&seq_dir.0.join("scratch")),
            inventory(&par_dir.0.join("scratch")),
            "trees differ at {threads} threads"
        );
    }
    // Sanity: the trees are not vacuously equal.
    assert!(inventory(&seq_dir.0.join("scratch")).len() > 240);
}

/// A corrupt blob in the middle of the file pass stops the report at the
/// SAME effect every time: everything before it Written, it Failed, and
/// everything after (files, links, chmods) NotAttempted — even though racing
/// workers may already have written later files.
#[test]
fn parallel_failure_report_is_deterministic_and_matches_sequential() {
    let (mut blobs, mut effects) = big_fixture();
    // Replace file #100's content address with one that lies.
    let lie = sha256_hex(b"the address a corrupt object claims");
    blobs
        .0
        .insert(lie.clone(), b"but these bytes hash elsewhere".to_vec());
    if let Effect::CreateFile { hash, size, .. } = &mut effects[105] {
        *hash = Some(lie);
        *size = Some(30);
    } else {
        panic!("fixture shape changed");
    }
    let plan = plan(effects);

    let seq_dir = TempDir::new("seq-fail");
    std::fs::create_dir(seq_dir.0.join("scratch")).unwrap();
    let seq = scratch_materialize_with_options(
        &plan,
        &authority(&seq_dir),
        &blobs,
        MaterializeOptions::default(),
    )
    .unwrap();
    assert!(!seq.completed);
    let failed: Vec<_> = seq
        .outcomes
        .iter()
        .enumerate()
        .filter(|(_, o)| matches!(o, EntryOutcome::Failed { .. }))
        .collect();
    assert_eq!(failed.len(), 1, "exactly one failure expected");
    assert!(seq
        .outcomes
        .iter()
        .any(|o| matches!(o, EntryOutcome::NotAttempted { .. })));

    for round in 0..6 {
        let par_dir = TempDir::new("par-fail");
        std::fs::create_dir(par_dir.0.join("scratch")).unwrap();
        let par = scratch_materialize_parallel(
            &plan,
            &authority(&par_dir),
            &blobs,
            MaterializeOptions::default(),
            8,
        )
        .unwrap();
        assert_eq!(
            receipt(&seq),
            receipt(&par),
            "round {round}: receipt differs"
        );
    }
}
