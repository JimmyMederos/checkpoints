use std::process::Command;

use checkpoint_store::{garbage_collect, GcRequest};

use super::{add_garbage, add_packed_garbage, fixture, readable, CLOCK};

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
