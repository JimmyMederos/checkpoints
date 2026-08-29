use std::path::PathBuf;

use checkpoint_fs::PlatformRootedDir;

fn root() -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "checkpoint-removal-witness-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn witnessed_regular_file_is_removed_and_parent_is_synced() {
    let path = root();
    std::fs::write(path.join("victim"), b"owned").unwrap();
    let authority = PlatformRootedDir::open(&path).unwrap();
    let witness = authority.witness_regular_file("victim").unwrap().unwrap();
    assert_eq!(witness.len(), 5);
    authority.ensure_dir_all("gc/run/removals").unwrap();
    assert!(authority
        .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
        .unwrap());
    assert!(authority
        .finish_staged_removal("gc/run/removals/victim")
        .unwrap());
    assert!(!path.join("victim").exists());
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
    assert!(authority
        .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
        .unwrap());
    assert!(!path.join("victim").exists());
    assert!(authority
        .restore_staged_removal("victim", "gc/run/removals/victim")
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
    authority
        .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
        .unwrap();
    std::fs::write(path.join("victim"), b"attacker").unwrap();
    let error = authority
        .restore_staged_removal("victim", "gc/run/removals/victim")
        .unwrap_err();
    assert_eq!(error.code, "fs/removal-recovery-conflict");
    assert_eq!(std::fs::read(path.join("victim")).unwrap(), b"attacker");
    assert_eq!(
        std::fs::read(path.join("gc/run/removals/victim")).unwrap(),
        b"owned"
    );
    std::fs::remove_dir_all(path).unwrap();
}
