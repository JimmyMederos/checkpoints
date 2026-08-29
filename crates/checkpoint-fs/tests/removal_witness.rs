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
    assert!(authority
        .remove_witnessed_file_durable("victim", &witness)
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
    let error = authority
        .remove_witnessed_file_durable("victim", &witness)
        .unwrap_err();
    assert_eq!(error.code, "fs/file-identity-changed");
    assert_eq!(std::fs::read(path.join("victim")).unwrap(), b"attacker");
    assert!(std::fs::read_dir(&path).unwrap().all(|entry| !entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".checkpoint-gc-remove-")));
    std::fs::remove_dir_all(path).unwrap();
}
