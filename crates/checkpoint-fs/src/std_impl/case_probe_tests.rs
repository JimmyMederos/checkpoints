use super::*;

#[test]
fn the_fdinfo_mount_id_is_read_and_agrees_with_statx() {
    assert_eq!(
        fdinfo_mnt_id("pos:\t0\nflags:\t02100000\nmnt_id:\t31\nino:\t2\n"),
        Some(31)
    );
    assert_eq!(fdinfo_mnt_id("pos:\t0\nflags:\t0\n"), None);
    // On a search-only (`O_PATH`) handle, as the ancestry walk holds
    // them, fdinfo answers on its own and names the same id as statx.
    let held = StdDir::open_root(&std::env::temp_dir()).unwrap();
    let parent = held.open_parent().unwrap();
    let from_fdinfo = fdinfo_mount_id(&parent.file).expect("fdinfo names a mount");
    if let Ok(stx) = rustix::fs::statx(&parent.file, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID) {
        if stx.stx_mask & StatxFlags::MNT_ID.bits() != 0 {
            assert_eq!(stx.stx_mnt_id, from_fdinfo);
        }
    }
    assert_eq!(
        parent.mount_tag().unwrap(),
        Some(from_fdinfo.to_le_bytes().to_vec())
    );
}

#[test]
fn the_mount_id_falls_back_to_fdinfo_only_when_statx_cannot_say() {
    let fdinfo = || Some(7);
    assert_eq!(mount_id_from(Ok(Some(3)), fdinfo).unwrap(), Some(3));
    // The mask left STATX_MNT_ID out (a kernel before 5.8).
    assert_eq!(mount_id_from(Ok(None), fdinfo).unwrap(), Some(7));
    // statx missing, or refused by a sandbox filter.
    assert_eq!(mount_id_from(Err(Errno::NOSYS), fdinfo).unwrap(), Some(7));
    assert_eq!(mount_id_from(Err(Errno::PERM), fdinfo).unwrap(), Some(7));
    // fdinfo unreadable too: no tag (the walk then refuses).
    assert_eq!(mount_id_from(Ok(None), || None).unwrap(), None);
    // Any other error is the answer, not a reason to guess.
    assert!(mount_id_from(Err(Errno::BADF), fdinfo).is_err());
}

fn dir(tag: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("ckpt-probe-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

/// W24, third review: the probe answered "exact" when it had nothing to
/// ask (an empty directory, names without an ASCII letter), so an empty
/// xfs ascii-ci or zfs-insensitive root read as exact. Nothing
/// conclusive is now `None`, which folds the boundaries on those types.
#[test]
fn the_case_probe_never_answers_exact_without_evidence() {
    let probe = |path: &std::path::Path| StdDir::open_root(path).unwrap().case_probe();
    let empty = dir("empty");
    assert_eq!(probe(&empty), None, "an empty directory proves nothing");

    let digits = dir("digits");
    std::fs::write(digits.join("123"), b"x").unwrap();
    std::fs::write(digits.join("4-5_6"), b"x").unwrap();
    assert_eq!(
        probe(&digits),
        None,
        "names without a cased letter prove nothing"
    );

    // On this case-sensitive temp filesystem, evidence says exact.
    let lettered = dir("lettered");
    std::fs::write(lettered.join("Readme.txt"), b"x").unwrap();
    assert_eq!(probe(&lettered), Some(false));
    // Both spellings present as two files: still exact.
    std::fs::write(lettered.join("rEADME.TXT"), b"y").unwrap();
    assert_eq!(probe(&lettered), Some(false));

    for path in [empty, digits, lettered] {
        let _ = std::fs::remove_dir_all(path);
    }
}
