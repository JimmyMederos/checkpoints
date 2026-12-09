use std::path::PathBuf;

use checkpoint_fs::PlatformRootedDir;
use checkpoint_fs::PublishOptions;

fn root() -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "checkpoint-removal-witness-{}-{}-{}",
        std::process::id(),
        {
            // The clock alone is not unique (a coarse Windows timer gives two
            // parallel tests the same reading); this counter is.
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        },
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&path).unwrap();
    path
}

#[test]
fn no_replace_publication_never_clobbers_an_existing_canonical_name() {
    let path = root();
    std::fs::create_dir_all(path.join("tmp")).unwrap();
    std::fs::create_dir_all(path.join("objects/aa")).unwrap();
    std::fs::write(path.join("objects/aa/address"), b"attacker").unwrap();
    let authority = PlatformRootedDir::open(&path).unwrap();
    let staged = authority
        .stage_publication("tmp", "gc-recover", b"validated", PublishOptions::DURABLE)
        .unwrap();
    let error = staged
        .promote_noreplace("objects/aa", "address", PublishOptions::DURABLE)
        .unwrap_err();
    assert!(error.code == "EEXIST" || error.code == "ERROR_FILE_EXISTS");
    assert_eq!(
        std::fs::read(path.join("objects/aa/address")).unwrap(),
        b"attacker"
    );
    assert!(std::fs::read_dir(path.join("tmp"))
        .unwrap()
        .next()
        .is_none());
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn witnessed_regular_file_is_removed_and_parent_is_synced() {
    let path = root();
    std::fs::write(path.join("victim"), b"owned").unwrap();
    let authority = PlatformRootedDir::open(&path).unwrap();
    let witness = authority.witness_regular_file("victim").unwrap().unwrap();
    assert_eq!(witness.len(), 5);
    authority.ensure_dir_all("gc/run/removals").unwrap();
    let staged = authority
        .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
        .unwrap()
        .unwrap();
    authority.finish_staged_removal(&staged).unwrap();
    assert!(!path.join("victim").exists());
    assert_eq!(
        std::fs::metadata(path.join("gc/run/removals/victim"))
            .unwrap()
            .len(),
        0
    );
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn same_name_attacker_replacement_is_never_deleted_or_certified() {
    let path = root();
    std::fs::write(path.join("victim"), b"owned").unwrap();
    let authority = PlatformRootedDir::open(&path).unwrap();
    let witness = authority.witness_regular_file("victim").unwrap().unwrap();
    std::fs::remove_file(path.join("victim")).unwrap();
    std::fs::write(path.join("victim"), b"attacker").unwrap();
    authority.ensure_dir_all("gc/run/removals").unwrap();
    let error = authority
        .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
        .unwrap_err();
    assert_eq!(error.code, "fs/file-identity-changed");
    assert_eq!(std::fs::read(path.join("victim")).unwrap(), b"attacker");
    assert!(!path.join("gc/run/removals/victim").exists());
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn crash_stranded_transition_restores_before_a_fresh_decision() {
    let path = root();
    std::fs::write(path.join("victim"), b"owned").unwrap();
    let authority = PlatformRootedDir::open(&path).unwrap();
    let witness = authority.witness_regular_file("victim").unwrap().unwrap();
    authority.ensure_dir_all("gc/run/removals").unwrap();
    let staged = authority
        .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
        .unwrap()
        .unwrap();
    assert!(!path.join("victim").exists());
    assert!(authority
        .restore_staged_removal("victim", "gc/run/removals/victim", &staged)
        .unwrap());
    assert_eq!(std::fs::read(path.join("victim")).unwrap(), b"owned");
    assert!(!path.join("gc/run/removals/victim").exists());
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn recovery_conflict_preserves_both_names_and_refuses() {
    let path = root();
    std::fs::write(path.join("victim"), b"owned").unwrap();
    let authority = PlatformRootedDir::open(&path).unwrap();
    let witness = authority.witness_regular_file("victim").unwrap().unwrap();
    authority.ensure_dir_all("gc/run/removals").unwrap();
    let staged = authority
        .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
        .unwrap()
        .unwrap();
    std::fs::write(path.join("victim"), b"attacker").unwrap();
    let error = authority
        .restore_staged_removal("victim", "gc/run/removals/victim", &staged)
        .unwrap_err();
    assert_eq!(error.code, "fs/removal-recovery-conflict");
    assert_eq!(std::fs::read(path.join("victim")).unwrap(), b"attacker");
    assert_eq!(
        std::fs::read(path.join("gc/run/removals/victim")).unwrap(),
        b"owned"
    );
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn final_effect_follows_retained_transition_not_a_same_name_replacement() {
    let path = root();
    std::fs::write(path.join("victim"), b"owned").unwrap();
    let authority = PlatformRootedDir::open(&path).unwrap();
    let witness = authority.witness_regular_file("victim").unwrap().unwrap();
    authority.ensure_dir_all("gc/run/removals").unwrap();
    let staged = authority
        .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
        .unwrap()
        .unwrap();
    std::fs::rename(
        path.join("gc/run/removals/victim"),
        path.join("gc/run/removals/displaced"),
    )
    .unwrap();
    std::fs::write(path.join("gc/run/removals/victim"), b"attacker").unwrap();
    let error = authority.finish_staged_removal(&staged).unwrap_err();
    assert_eq!(error.code, "fs/file-identity-changed");
    assert_eq!(
        std::fs::read(path.join("gc/run/removals/victim")).unwrap(),
        b"attacker"
    );
    assert_eq!(
        std::fs::read(path.join("gc/run/removals/displaced")).unwrap(),
        b"owned",
        "finish_staged_removal must never truncate the old inode"
    );
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn atomic_stage_and_restore_never_replace_a_racing_destination() {
    let path = root();
    std::fs::write(path.join("victim"), b"owned").unwrap();
    let authority = PlatformRootedDir::open(&path).unwrap();
    let witness = authority.witness_regular_file("victim").unwrap().unwrap();
    authority.ensure_dir_all("gc/run/removals").unwrap();
    std::fs::write(path.join("gc/run/removals/victim"), b"planted").unwrap();
    let error = authority
        .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
        .unwrap_err();
    assert_eq!(error.code, "fs/removal-transition-exists");
    assert_eq!(std::fs::read(path.join("victim")).unwrap(), b"owned");
    assert_eq!(
        std::fs::read(path.join("gc/run/removals/victim")).unwrap(),
        b"planted"
    );
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn hard_linked_staged_removal_swaps_marker_without_truncating_shared_inode() {
    let path = root();
    let outside = root();
    std::fs::write(path.join("victim"), b"shared-payload").unwrap();
    let backup_before = outside.join("backup-before-stage");
    std::fs::hard_link(path.join("victim"), &backup_before).unwrap();

    let authority = PlatformRootedDir::open(&path).unwrap();
    let witness = authority.witness_regular_file("victim").unwrap().unwrap();
    authority.ensure_dir_all("gc/run/removals").unwrap();
    let staged = authority
        .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
        .unwrap()
        .unwrap();
    // Simulate a backup hard-linking the staged file right before the swap.
    let backup_staged = outside.join("backup-from-staged");
    std::fs::hard_link(path.join("gc/run/removals/victim"), &backup_staged).unwrap();

    authority.finish_staged_removal(&staged).unwrap();
    assert!(!path.join("victim").exists());
    assert_eq!(
        std::fs::metadata(path.join("gc/run/removals/victim"))
            .unwrap()
            .len(),
        0,
        "staged name should be atomically replaced by a fresh 0-byte marker"
    );
    assert_eq!(
        std::fs::read(&backup_before).unwrap(),
        b"shared-payload",
        "pre-existing hard link must keep its bytes intact"
    );
    assert_eq!(
        std::fs::read(&backup_staged).unwrap(),
        b"shared-payload",
        "hard link created at staged path just before swap must keep its bytes intact"
    );
    std::fs::remove_dir_all(outside).unwrap();
    std::fs::remove_dir_all(path).unwrap();
}
