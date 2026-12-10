use std::process::Command;

use checkpoint_store::{garbage_collect, GcRequest};

use super::{add_garbage, add_packed_garbage, fixture, readable, resume, run_dirs, CLOCK};

/// Crash proofs for the atomic marker swap in `finish_staged_removal`:
/// - `gc:removal-marker-created-before-swap`: a 0-byte temp marker sits beside
///   the staged inode; cold recovery tolerates the temp marker, restores the
///   stranded object, re-marks, sweeps, and records the right `swept.jsonl` rows.
/// - `gc:removal-marker-swapped-dir-unsynced`: the 0-byte marker has replaced
///   the staged entry before `swept.jsonl` is written; cold recovery reconciles
///   the `present: true` swept row.
///
/// In both windows, an external hard link to the swept object keeps its bytes.
pub(super) fn marker_swap_crash_case(seam: &str, scale: usize) {
    use checkpoint_integrity::receipts::{explain_missing_object, StoreFs, GONE_RETIRED};

    let root = fixture(&format!("{}-{scale}", seam.replace(':', "-")));
    let (records, blobs) = add_garbage(&root, scale, scale);
    let record_ids: Vec<String> = records
        .iter()
        .map(|p| p.file_stem().unwrap().to_string_lossy().into_owned())
        .collect();
    let blob_ids: Vec<String> = blobs
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    let backup_dir = root.with_extension("marker-swap-backup");
    std::fs::create_dir_all(&backup_dir).unwrap();
    let mut backups = Vec::new();
    for (idx, path) in records.iter().chain(&blobs).enumerate() {
        let bytes = std::fs::read(path).unwrap();
        let copy = backup_dir.join(format!("copy-{idx}"));
        std::fs::hard_link(path, &copy).unwrap();
        backups.push((copy, bytes));
    }

    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--probe", root.to_str().unwrap()])
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", seam)
        .env("CHECKPOINT_RS_NOW_MS", CLOCK)
        .output()
        .unwrap();
    assert!(!output.status.success(), "{seam}: child must die at seam");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(&format!("CRASH-POINT {seam}")),
        "{seam}: missing crash marker"
    );

    let runs = run_dirs(&root);
    assert_eq!(runs.len(), 1, "{seam}");
    let crashed_run = &runs[0];
    assert!(!crashed_run.join("done.json").exists(), "{seam}");
    let removal_entries: Vec<(String, u64)> = std::fs::read_dir(crashed_run.join("removals"))
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            let len = entry.metadata().unwrap().len();
            (name, len)
        })
        .collect();
    match seam {
        "gc:removal-marker-created-before-swap" => {
            assert!(
                removal_entries
                    .iter()
                    .any(|(name, len)| checkpoint_fs::is_removal_marker_name(name) && *len == 0),
                "{seam}: expected 0-byte temp marker in removals/: {removal_entries:?}"
            );
            assert!(
                removal_entries
                    .iter()
                    .any(|(name, len)| !checkpoint_fs::is_removal_marker_name(name) && *len > 0),
                "{seam}: expected non-empty staged object beside temp marker: {removal_entries:?}"
            );
        }
        "gc:removal-marker-swapped-dir-unsynced" => {
            assert!(
                removal_entries
                    .iter()
                    .all(|(name, _)| !checkpoint_fs::is_removal_marker_name(name)),
                "{seam}: temp marker should already be renamed over staged entry: {removal_entries:?}"
            );
            assert!(
                removal_entries.iter().any(|(_, len)| *len == 0),
                "{seam}: expected 0-byte swapped marker in removals/: {removal_entries:?}"
            );
            assert!(
                !crashed_run.join("swept.jsonl").exists(),
                "{seam}: first swept row has not been written yet"
            );
        }
        other => panic!("unexpected marker swap seam {other}"),
    }
    for (copy, bytes) in &backups {
        assert_eq!(
            &std::fs::read(copy).unwrap(),
            bytes,
            "{seam}: hard-linked backup must stay intact after crash"
        );
    }

    resume(&root, crashed_run);
    assert!(
        records.iter().chain(&blobs).all(|p| !p.exists()),
        "{seam}: every orphan collected after cold resume"
    );
    let fs = StoreFs::open(&root);
    for id in &record_ids {
        assert_eq!(
            explain_missing_object(&fs, &root, "record", id).state,
            GONE_RETIRED,
            "{seam}: record {id} must have a retired swept receipt"
        );
    }
    for id in &blob_ids {
        assert_eq!(
            explain_missing_object(&fs, &root, "blob", id).state,
            GONE_RETIRED,
            "{seam}: blob {id} must have a retired swept receipt"
        );
    }
    for (copy, bytes) in &backups {
        assert_eq!(
            &std::fs::read(copy).unwrap(),
            bytes,
            "{seam}: hard-linked backup must stay intact after cold resume"
        );
    }
    std::fs::remove_dir_all(&backup_dir).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

/// Hard-linked files (such as `cp -al` / `rsync --link-dest` backups) must keep
/// their bytes AND still preserve crash-recovery receipt provenance when GC
/// crashes between finishing a removal transition and writing `swept.jsonl`.
pub(super) fn hard_linked_crash_provenance_case() {
    use checkpoint_integrity::receipts::{explain_missing_object, StoreFs, GONE_RETIRED};

    // 1. Hard-linked loose blob crashing at `gc:blob-deleted-index-unwritten`.
    let root = fixture("hardlink-loose-crash");
    let (_, blobs) = add_garbage(&root, 0, 1);
    let blob_path = &blobs[0];
    let blob_id = blob_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let blob_bytes = std::fs::read(blob_path).unwrap();
    let backup_dir = root.with_extension("hardlink-backup");
    std::fs::create_dir_all(&backup_dir).unwrap();
    let backup_blob = backup_dir.join("loose-blob");
    std::fs::hard_link(blob_path, &backup_blob).unwrap();

    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--probe", root.to_str().unwrap()])
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", "gc:blob-deleted-index-unwritten")
        .env("CHECKPOINT_RS_NOW_MS", CLOCK)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout)
        .contains("CRASH-POINT gc:blob-deleted-index-unwritten"));
    assert_eq!(
        std::fs::read(&backup_blob).unwrap(),
        blob_bytes,
        "backup copy must remain intact immediately after crashed GC"
    );

    std::env::remove_var("CHECKPOINT_ALLOW_CRASH_POINTS");
    std::env::remove_var("CHECKPOINT_CRASH_AT");
    std::env::set_var("CHECKPOINT_RS_NOW_MS", CLOCK);
    garbage_collect(GcRequest {
        root: root.clone(),
        consented: true,
        project_id: None,
    })
    .unwrap();
    assert!(!blob_path.exists());
    assert_eq!(
        std::fs::read(&backup_blob).unwrap(),
        blob_bytes,
        "backup copy must remain intact after cold recovery"
    );
    let fs = StoreFs::open(&root);
    assert_eq!(
        explain_missing_object(&fs, &root, "blob", &blob_id).state,
        GONE_RETIRED,
        "hard-linked loose blob swept before crash must reconcile to retired"
    );
    std::fs::remove_dir_all(&backup_dir).unwrap();
    std::fs::remove_dir_all(&root).unwrap();

    // 2. Hard-linked old pack crashing at `gc:pack-old-removed-rows-unwritten`.
    let root = fixture("hardlink-pack-crash");
    let (pack_path, orphans, survivor) = add_packed_garbage(&root, 1);
    let pack_bytes = std::fs::read(&pack_path).unwrap();
    let backup_dir = root.with_extension("hardlink-pack-backup");
    std::fs::create_dir_all(&backup_dir).unwrap();
    let backup_pack = backup_dir.join("old.pack");
    std::fs::hard_link(&pack_path, &backup_pack).unwrap();

    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--probe", root.to_str().unwrap()])
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", "gc:pack-old-removed-rows-unwritten")
        .env("CHECKPOINT_RS_NOW_MS", CLOCK)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout)
        .contains("CRASH-POINT gc:pack-old-removed-rows-unwritten"));
    assert_eq!(
        std::fs::read(&backup_pack).unwrap(),
        pack_bytes,
        "backup pack copy must remain intact immediately after crashed GC"
    );

    std::env::remove_var("CHECKPOINT_ALLOW_CRASH_POINTS");
    std::env::remove_var("CHECKPOINT_CRASH_AT");
    std::env::set_var("CHECKPOINT_RS_NOW_MS", CLOCK);
    garbage_collect(GcRequest {
        root: root.clone(),
        consented: true,
        project_id: None,
    })
    .unwrap();
    assert!(!pack_path.exists());
    assert!(readable(&root, &survivor));
    assert!(!readable(&root, &orphans[0]));
    assert_eq!(
        std::fs::read(&backup_pack).unwrap(),
        pack_bytes,
        "backup pack copy must remain intact after cold recovery"
    );
    let fs = StoreFs::open(&root);
    assert_eq!(
        explain_missing_object(&fs, &root, "blob", &orphans[0]).state,
        GONE_RETIRED,
        "hard-linked old pack's dropped blob must reconcile to retired"
    );
    std::fs::remove_dir_all(&backup_dir).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}
