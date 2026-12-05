//! What a destination filesystem says about names (docs/HAZARDS.md W24).

use checkpoint_fs::NameSemantics;

#[test]
fn windows_like_filesystems_are_named_by_their_magic() {
    for (magic, what) in [
        (0x4d44, "vfat / msdos"),
        (0x2011_BAB0, "exfat"),
        (0xFE53_4D42, "smb2"),
        (0xFF53_4D42, "cifs"),
        (0x517B, "smb"),
        (0x7366_746e, "ntfs3"),
        (0x5346_544e, "ntfs (legacy driver)"),
        (0x6573_5546, "fuse and fuseblk (ntfs-3g, exfat-fuse, ...)"),
    ] {
        let semantics = NameSemantics::of_linux_magic(magic);
        assert!(semantics.case_insensitive && semantics.ntfs_names, "{what}");
        assert!(
            semantics.folds_boundaries() && semantics.refuses_aliases(),
            "{what}"
        );
    }
}

/// Only a filesystem KNOWN to be POSIX is judged by exact names (and even
/// then the directory is asked: casefold, a case probe).
#[test]
fn known_posix_filesystems_are_exact() {
    for (magic, what) in [
        (0xEF53_u32, "ext2/3/4"),
        (0xF2F5_2010, "f2fs"),
        (0x9123_683E, "btrfs"),
        (0x0102_1994, "tmpfs"),
        (0x8584_58F6, "ramfs"),
        (0x5846_5342, "xfs"),
        (0x2FC1_2FC1, "zfs"),
        (0x794C_7630, "overlayfs"),
        (0xCA45_1A4E, "bcachefs"),
        (0xF15F, "ecryptfs"),
    ] {
        let semantics = NameSemantics::of_linux_magic(magic);
        assert!(!semantics.folds_boundaries(), "{what}");
        assert!(!semantics.refuses_aliases(), "{what}");
    }
    // Which of them a case probe must confirm (they can fold without a
    // per-directory flag), and which only a casefold flag can make fold.
    for (magic, what) in [
        (0x5846_5342_u32, "xfs (ascii-ci)"),
        (0x2FC1_2FC1, "zfs (casesensitivity)"),
        (0x794C_7630, "overlayfs (over either)"),
        (0xF15F, "ecryptfs (plaintext names over either)"),
    ] {
        assert!(NameSemantics::linux_type_may_fold(magic), "{what}");
        assert!(
            !NameSemantics::linux_type_folds_only_by_flag(magic),
            "{what}"
        );
    }
    for magic in [
        0xEF53_u32,
        0xF2F5_2010,
        0x9123_683E,
        0x0102_1994,
        0x8584_58F6,
        0xCA45_1A4E,
    ] {
        assert!(
            NameSemantics::linux_type_folds_only_by_flag(magic),
            "{magic:#x}"
        );
        assert!(!NameSemantics::linux_type_may_fold(magic), "{magic:#x}");
    }
    // A directory the probe cannot answer for, on a type that may fold,
    // folds the boundaries and refuses nothing (third review of W24).
    let unknown_case = NameSemantics {
        may_fold_case: true,
        ..NameSemantics::default()
    };
    assert!(unknown_case.folds_boundaries() && !unknown_case.refuses_aliases());
}

/// Review of W24: an unrecognised filesystem was judged by exact names, so a
/// `.GIT/config` restored into a repository on WSL's `/mnt/c` (9p over NTFS)
/// or an NFS export of a case-insensitive server wrote the real
/// `.git/config`. It now folds the boundaries and refuses alias shapes,
/// without the collision and Win32-character refusals of a known NTFS.
#[test]
fn an_unrecognised_filesystem_folds_and_refuses_aliases() {
    for (magic, what) in [
        (0x0102_1997_u32, "9p (WSL drvfs)"),
        (0x6969, "nfs"),
        (0x482b, "hfsplus"),
        (0x00C3_6400, "ceph"),
        (0x1234_5678, "something new"),
    ] {
        let semantics = NameSemantics::of_linux_magic(magic);
        assert!(semantics.uncertain, "{what}");
        assert!(semantics.folds_boundaries(), "{what}");
        assert!(semantics.refuses_aliases(), "{what}");
        assert!(
            !semantics.case_insensitive && !semantics.ntfs_names,
            "{what}"
        );
    }
}

#[test]
fn the_platform_default_is_windows_on_windows_and_posix_elsewhere() {
    assert_eq!(NameSemantics::PLATFORM.case_insensitive, cfg!(windows));
    assert_eq!(NameSemantics::PLATFORM.ntfs_names, cfg!(windows));
    assert!(!NameSemantics::default().folds_boundaries());
}

/// A directory that cannot be opened is judged by the strictest rules.
#[test]
fn an_unopenable_directory_is_judged_strictly() {
    let semantics = checkpoint_fs::name_semantics_at(std::path::Path::new(
        "/nonexistent/checkpoint-name-semantics",
    ));
    assert_eq!(semantics, NameSemantics::STRICTEST);
}

/// The temp directory this suite runs on is an ordinary Linux filesystem
/// (ext4 or tmpfs in CI): POSIX names, so `.GIT` is project data there. The
/// case probe sees a name in another case as absent.
#[cfg(target_os = "linux")]
#[test]
fn an_ordinary_linux_directory_has_posix_names() {
    let dir = std::env::temp_dir().join(format!("ckpt-names-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("Sub")).unwrap();
    std::fs::write(dir.join("Readme.txt"), b"x").unwrap();
    let semantics = checkpoint_fs::name_semantics_at(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        !semantics.folds_boundaries(),
        "{} reads as {semantics:?}; is the temp directory on FAT, SMB, NFS or casefold?",
        std::env::temp_dir().display()
    );
}

/// macOS, the descriptor backend: an APFS directory reports the volume's
/// case rule, found by asking the directory. CI runs this on a
/// case-insensitive and a case-sensitive APFS volume and says which through
/// `CKPT_TEST_APFS_CASE`; without it, either rule is accepted, never the
/// strictest fallback (which would mean the volume was not recognized).
#[cfg(target_os = "macos")]
#[test]
fn an_apfs_directory_reports_its_case_rule() {
    use checkpoint_fs::StdRootedDir;
    let dir = std::env::temp_dir().join(format!("ckpt-apfs-names-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Readme.txt"), b"x").unwrap();
    let semantics = StdRootedDir::open(&dir).unwrap().name_semantics();
    let _ = std::fs::remove_dir_all(&dir);
    let insensitive = NameSemantics {
        case_insensitive: true,
        ..NameSemantics::default()
    };
    match std::env::var("CKPT_TEST_APFS_CASE").as_deref() {
        Ok("sensitive") => assert_eq!(semantics, NameSemantics::default()),
        Ok("insensitive") => assert_eq!(semantics, insensitive),
        Ok(other) => panic!("CKPT_TEST_APFS_CASE={other:?}: expected sensitive or insensitive"),
        Err(_) => assert!(
            semantics == NameSemantics::default() || semantics == insensitive,
            "{semantics:?}"
        ),
    }
}

#[cfg(target_os = "macos")]
#[test]
fn apfs_native_lookups_agree_with_the_component_policy() {
    let dir = std::env::temp_dir().join(format!("ckpt-apfs-equivalence-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let scratch = Scratch(dir);
    let dir = &scratch.0;
    let staged = std::env::var("CKPT_TEST_APFS_CASE").ok();
    let root = checkpoint_fs::StdRootedDir::open(dir).unwrap();

    // An empty directory has no evidence of its own. Unless a directory
    // above it on the volume lists two names differing only in case, the
    // policy folds; on a case-insensitive volume it always folds.
    let empty_policy = root.apfs_name_policy().expect("staged APFS volume");
    if staged.as_deref() == Some("insensitive") {
        assert!(empty_policy.folds_case());
    }
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);

    // Sensitivity is proven only by two names that differ only in case
    // and are distinct entries. A case-insensitive volume opens the second
    // spelling as the first entry.
    std::fs::write(dir.join("Pair"), b"first").unwrap();
    let pair = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join("PAIR"));
    let sensitive = match pair {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(error) => panic!("creating PAIR: {error}"),
    };
    match staged.as_deref() {
        Some("sensitive") => assert!(sensitive),
        Some("insensitive") => assert!(!sensitive),
        Some(other) => panic!("unknown staged APFS case rule {other:?}"),
        None => {}
    }
    let policy = root.apfs_name_policy().unwrap();
    assert_eq!(policy.folds_case(), !sensitive);
    // An empty directory below, whose name has no letters, reads the rule
    // from the listing above it on the same volume.
    std::fs::create_dir(dir.join("123")).unwrap();
    let nested = root.open_child_root("123").unwrap();
    assert_eq!(nested.apfs_name_policy(), Some(policy));
    assert_eq!(std::fs::read_dir(dir.join("123")).unwrap().count(), 0);
    drop(nested);
    std::fs::remove_dir(dir.join("123")).unwrap();

    let stored = "Café";
    std::fs::write(dir.join(stored), b"same entry").unwrap();
    let key = policy.component_key(stored).unwrap();
    for spelling in ["Cafe\u{301}", "CAFÉ", "CAFE\u{301}", "Different"] {
        let resolves = match std::fs::read(dir.join(spelling)) {
            Ok(bytes) => {
                assert_eq!(bytes, b"same entry");
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => panic!("looking up {spelling:?}: {error}"),
        };
        assert_eq!(
            policy.component_key(spelling).unwrap().collides_with(&key),
            resolves,
            "{spelling:?}"
        );
    }
    // APFS keeps the stored spelling.
    let names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(names.iter().any(|name| name == stored), "{names:?}");
    assert!(!names.iter().any(|name| name == "Cafe\u{301}"), "{names:?}");
}
