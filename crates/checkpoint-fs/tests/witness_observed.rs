//! `witness_observed`: a descriptor-free observation turns back into a live
//! removal witness only for the very file that was observed.

use checkpoint_fs::PlatformRootedDir;

fn scratch(name: &str) -> checkpoint_testdir::TestDir {
    let dir = std::env::temp_dir().join(format!("ckpt-fs-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    checkpoint_testdir::TestDir::adopt(dir)
}

#[test]
fn observation_round_trips_and_refuses_a_replaced_file() {
    let dir = scratch("observed");
    std::fs::write(dir.join("f"), b"one").unwrap();
    let root = PlatformRootedDir::open(&dir).unwrap();
    let observed = root
        .witness_regular_file("f")
        .unwrap()
        .unwrap()
        .observation();

    let witness = root.witness_observed("f", &observed).unwrap().unwrap();
    assert_eq!(witness.len(), 3);
    drop(witness);

    // Same name, different file (a new inode): refused, nothing removed.
    std::fs::remove_file(dir.join("f")).unwrap();
    std::fs::write(dir.join("f"), b"two!").unwrap();
    let error = root.witness_observed("f", &observed).err().unwrap();
    assert_eq!(error.code, "fs/file-identity-changed");
    assert!(dir.join("f").exists());

    // Vanished: an answer, not an error.
    std::fs::remove_file(dir.join("f")).unwrap();
    assert!(root.witness_observed("f", &observed).unwrap().is_none());
    std::fs::remove_dir_all(&dir).unwrap();
}
