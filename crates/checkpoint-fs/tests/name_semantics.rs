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
        let semantics = NameSemantics::of_linux_magic(magic).expect(what);
        assert!(semantics.case_insensitive && semantics.ntfs_names, "{what}");
        assert!(semantics.folds_boundaries(), "{what}");
    }
    for (magic, what) in [
        (0xEF53_u32, "ext4"),
        (0x0102_1994, "tmpfs"),
        (0x9123_683E, "btrfs"),
        (0x5846_5342, "xfs"),
        (0xF2F5_2010, "f2fs"),
    ] {
        assert_eq!(NameSemantics::of_linux_magic(magic), None, "{what}");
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
    assert!(semantics.case_insensitive && semantics.ntfs_names);
}

/// The temp directory this suite runs on is an ordinary Linux filesystem
/// (ext4 or tmpfs in CI): POSIX names, so `.GIT` is project data there.
#[cfg(target_os = "linux")]
#[test]
fn an_ordinary_linux_directory_has_posix_names() {
    let dir = std::env::temp_dir();
    let semantics = checkpoint_fs::name_semantics_at(&dir);
    assert!(
        !semantics.folds_boundaries(),
        "{} reads as {semantics:?}; is the temp directory on FAT, SMB or casefold?",
        dir.display()
    );
}
