use super::{TempDir, WinRootedDir};

/// F3 of the PR #3 review, against the real volume. NTFS decides which names
/// are one file by its `$UpCase` table; this asks it. Every BMP character is
/// created as `q<c>` with its own spelling as the content; when the create
/// finds the name already taken, the content says which earlier character it
/// is the same file as. Every such pair NTFS pairs must also fold together
/// under `fold_for_ntfs`, or the planner would write two "different" names
/// into one file. (The fold may pair MORE than NTFS: that only refuses a
/// restore that would have worked.)
#[test]
fn every_pair_of_names_this_ntfs_volume_treats_as_one_folds_together() {
    use std::io::Write;
    let tmp = TempDir::new("ntfs-aliases");
    let dir = tmp.path().join("aliases");
    std::fs::create_dir_all(&dir).unwrap();
    let mut aliases: Vec<(char, char)> = Vec::new();
    let mut created = 0usize;
    for unit in 0x20u32..=0xFFFF {
        // Surrogates are not characters; the names NTFS refuses are skipped.
        let Some(c) = char::from_u32(unit) else {
            continue;
        };
        if checkpoint_fs::ntfs::unwritable_reason(&format!("q{c}")).is_some() {
            continue;
        }
        let path = dir.join(format!("q{c}"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                write!(file, "{c}").unwrap();
                created += 1;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let first = std::fs::read_to_string(&path).unwrap();
                let first = first.chars().next().expect("the file holds its creator");
                aliases.push((first, c));
            }
            Err(_) => {} // a name this volume refuses for another reason
        }
    }
    assert!(created > 60_000, "only {created} names were created");
    assert!(
        aliases.len() > 500,
        "NTFS paired only {} characters; the experiment did not run",
        aliases.len()
    );
    // The review's pair is among them on any volume with the standard table.
    assert!(aliases.contains(&('\u{3c3}', '\u{3a3}')) || aliases.contains(&('\u{3a3}', '\u{3c3}')));
    for (a, b) in aliases {
        assert_eq!(
            checkpoint_fs::ntfs::fold_for_ntfs(&format!("q{a}")),
            checkpoint_fs::ntfs::fold_for_ntfs(&format!("q{b}")),
            "NTFS treats {a:?} (U+{:04X}) and {b:?} (U+{:04X}) as one name; the fold keeps them apart",
            a as u32,
            b as u32
        );
    }
}

/// A rename that is not allowed to replace never does: the name is taken, so
/// it fails `AlreadyExists` and both files are whole (the engine publishes
/// quarantine and pack names this way).
#[test]
fn a_rename_that_may_not_replace_leaves_an_existing_name_alone() {
    let tmp = TempDir::new("win-rename-noreplace");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    std::fs::write(root_path.join("from.txt"), "FROM").unwrap();
    std::fs::write(root_path.join("to.txt"), "TO").unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();
    let err = rooted.rename_noreplace("from.txt", "to.txt").unwrap_err();
    assert_eq!(err.code, "EEXIST", "{err:?}");
    assert_eq!(
        std::fs::read_to_string(root_path.join("from.txt")).unwrap(),
        "FROM"
    );
    assert_eq!(
        std::fs::read_to_string(root_path.join("to.txt")).unwrap(),
        "TO"
    );
    rooted.rename_noreplace("from.txt", "new.txt").unwrap();
    assert_eq!(
        std::fs::read_to_string(root_path.join("new.txt")).unwrap(),
        "FROM"
    );
    assert!(!root_path.join("from.txt").exists());
}

/// F2 of the PR #3 review: a name NTFS cannot create is `EINVAL` from the
/// backend, not `UNKNOWN: rename failed`.
#[test]
fn a_rename_to_a_name_ntfs_refuses_reports_einval_not_unknown() {
    let tmp = TempDir::new("win-rename-badname");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    std::fs::write(root_path.join("from.txt"), "FROM").unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();
    // The path validator refuses `|` only on the way in from the planner; the
    // backend call is what is asked here, so go below it.
    use checkpoint_fs::backend::windows_impl::WinDir;
    use checkpoint_fs::backend::DirHandle;
    let dir = WinDir::open_root(&root_path).unwrap();
    for bad in ["a|b", "a?b", "a<b", "a*b"] {
        let err = dir
            .rename(
                std::ffi::OsStr::new("from.txt"),
                &dir,
                std::ffi::OsStr::new(bad),
            )
            .unwrap_err();
        assert_eq!(
            checkpoint_format::os_code::os_code(&err),
            "EINVAL",
            "{bad}: {err:?}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(root_path.join("from.txt")).unwrap(),
        "FROM"
    );
    drop(rooted);
}

/// A file renamed over a directory (empty or not) is refused, nothing changes,
/// and the refusal keeps the spelling it always had on Windows: access denied
/// (`EACCES`). The POSIX-semantics replace reports the kernel's
/// STATUS_FILE_IS_A_DIRECTORY, which the open path maps to ERROR_DIRECTORY
/// (`ENOTDIR`, a wrong-type answer); for a rename that is a different and
/// misleading word for the same refusal. Found by CI (the restore materialize
/// seam test planting a directory where a file is being published).
#[test]
fn a_rename_of_a_file_over_a_directory_is_refused_as_access_denied_and_changes_nothing() {
    use checkpoint_fs::backend::windows_impl::WinDir;
    use checkpoint_fs::backend::DirHandle;
    let tmp = TempDir::new("win-rename-over-dir");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(root_path.join("full")).unwrap();
    std::fs::create_dir_all(root_path.join("empty")).unwrap();
    std::fs::write(root_path.join("full").join("inner"), "USER DATA").unwrap();
    std::fs::write(root_path.join("from.txt"), "FROM").unwrap();
    let dir = WinDir::open_root(&root_path).unwrap();
    for target in ["full", "empty"] {
        let err = dir
            .rename(
                std::ffi::OsStr::new("from.txt"),
                &dir,
                std::ffi::OsStr::new(target),
            )
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(5), "{target}: {err:?}");
        assert_eq!(
            checkpoint_format::os_code::os_code(&err),
            "EACCES",
            "{target}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(root_path.join("from.txt")).unwrap(),
        "FROM"
    );
    assert_eq!(
        std::fs::read_to_string(root_path.join("full").join("inner")).unwrap(),
        "USER DATA"
    );
    assert!(root_path.join("empty").is_dir());
}

/// PR #3 review 2, item 1: the rename request is variable-length, and the
/// kernel refuses one shorter than `size_of::<FILE_RENAME_INFORMATION>()`
/// (24 bytes) with STATUS_INFO_LENGTH_MISMATCH. A one-character name made a
/// 22-byte request, so no file called `a`, `x` or `1` could be restored.
/// Names of 1, 2 and many characters, replacing and not replacing, in the
/// root and in a subdirectory, through the backend itself.
#[test]
fn a_rename_to_a_name_of_one_two_or_many_characters_works_in_the_root_and_a_subdirectory() {
    use checkpoint_fs::backend::windows_impl::WinDir;
    use checkpoint_fs::backend::DirHandle;
    use std::ffi::OsStr;
    let tmp = TempDir::new("win-rename-short-names");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(root_path.join("Dir")).unwrap();
    let long = "n".repeat(200);
    let names = [
        "a".to_string(),
        "x".into(),
        "1".into(),
        "\u{e9}".into(),
        "ab".into(),
        "abc".into(),
        long,
    ];
    let root = WinDir::open_root(&root_path).unwrap();
    let sub = root.open_subdir(OsStr::new("Dir")).unwrap();
    for (dir, base) in [(&root, root_path.clone()), (&sub, root_path.join("Dir"))] {
        for name in &names {
            for replace in [false, true] {
                let from = format!("from-{}", name.chars().count());
                std::fs::write(base.join(&from), format!("new {name}")).unwrap();
                if replace {
                    // The replace case: the name is already taken.
                    std::fs::write(base.join(name), "old").unwrap();
                    dir.rename(OsStr::new(&from), dir, OsStr::new(name))
                        .unwrap_or_else(|e| panic!("replace {name:?}: {e:?}"));
                } else {
                    dir.rename_noreplace(OsStr::new(&from), dir, OsStr::new(name))
                        .unwrap_or_else(|e| panic!("create {name:?}: {e:?}"));
                }
                assert_eq!(
                    std::fs::read_to_string(base.join(name)).unwrap(),
                    format!("new {name}")
                );
                assert!(!base.join(&from).exists(), "{name:?} left its source");
                std::fs::remove_file(base.join(name)).unwrap();
            }
        }
    }
    // Moving between two directories, to a one-character name.
    std::fs::write(root_path.join("mv"), "moved").unwrap();
    root.rename(OsStr::new("mv"), &sub, OsStr::new("q"))
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(root_path.join("Dir").join("q")).unwrap(),
        "moved"
    );
}

/// PR #3 review 2, item 1 (struct-length audit): a `UNICODE_STRING` counts its
/// bytes in a `u16`. A name of 32769 units is 65538 bytes, which wrapped to 2:
/// the kernel was asked for the FIRST CHARACTER of it, so an open of an
/// absurd name opened (and a delete could remove) the file called `a`. The
/// path validator stops such a name on the way in; the backend must too.
#[test]
fn a_name_too_long_for_a_counted_string_is_refused_not_truncated_to_another_file() {
    use checkpoint_fs::backend::windows_impl::WinDir;
    use checkpoint_fs::backend::DirHandle;
    use std::ffi::OsStr;
    let tmp = TempDir::new("win-name-wraps");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    std::fs::write(root_path.join("a"), "USER DATA").unwrap();
    let dir = WinDir::open_root(&root_path).unwrap();
    let wrapping = format!("a{}", "b".repeat(32768));
    assert_eq!(
        (wrapping.len() * 2) as u16,
        2,
        "the fixture must wrap to one unit"
    );
    assert!(
        dir.open_file(OsStr::new(&wrapping)).is_err(),
        "opened some file"
    );
    assert!(
        dir.remove_file(OsStr::new(&wrapping)).is_err(),
        "removed some file"
    );
    assert!(dir.symlink_metadata(OsStr::new(&wrapping)).is_err());
    std::fs::write(root_path.join("from"), "F").unwrap();
    assert!(dir
        .rename(OsStr::new("from"), &dir, OsStr::new(&wrapping))
        .is_err());
    assert_eq!(
        std::fs::read_to_string(root_path.join("a")).unwrap(),
        "USER DATA"
    );
}

/// PR #3 review 2, item 5: the backend refuses a name that is not one plain
/// component before the kernel sees it, whatever the layer above did. A
/// relative `FileName` with a separator is a path below `RootDirectory`; this
/// would have replaced `sub\inner` (or climbed out with `..`).
#[test]
fn the_backend_refuses_a_name_that_is_not_one_component_and_changes_nothing() {
    use checkpoint_fs::backend::windows_impl::WinDir;
    use checkpoint_fs::backend::DirHandle;
    use std::ffi::OsStr;
    let tmp = TempDir::new("win-name-not-component");
    let root_path = tmp.path().join("outer").join("root");
    std::fs::create_dir_all(root_path.join("sub")).unwrap();
    std::fs::write(root_path.join("sub").join("inner"), "INNER").unwrap();
    std::fs::write(tmp.path().join("outer").join("esc"), "OUTSIDE").unwrap();
    std::fs::write(root_path.join("from"), "F").unwrap();
    let dir = WinDir::open_root(&root_path).unwrap();
    for bad in [
        "sub\\inner",
        "sub/inner",
        "..\\esc",
        "../esc",
        "..",
        ".",
        "",
        "\\\\?\\C:\\x",
        "\\??\\C:\\x",
        "a\0b",
    ] {
        let err = dir
            .rename(OsStr::new("from"), &dir, OsStr::new(bad))
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(123), "rename to {bad:?}: {err:?}");
        assert_eq!(
            checkpoint_format::os_code::os_code(&err),
            "EINVAL",
            "{bad:?}"
        );
    }
    for bad in ["sub\\inner", "sub/inner", "..\\esc", ".."] {
        assert!(dir.open_file(OsStr::new(bad)).is_err(), "{bad:?}");
        assert!(dir.remove_file(OsStr::new(bad)).is_err(), "{bad:?}");
        assert!(dir.symlink_metadata(OsStr::new(bad)).is_err(), "{bad:?}");
        assert!(dir.open_subdir(OsStr::new(bad)).is_err(), "{bad:?}");
    }
    let read = |p: std::path::PathBuf| std::fs::read_to_string(p).unwrap();
    assert_eq!(read(root_path.join("sub").join("inner")), "INNER");
    assert_eq!(read(tmp.path().join("outer").join("esc")), "OUTSIDE");
    assert_eq!(read(root_path.join("from")), "F");
}

/// `entry_file_id` opens the entry itself with attributes-only access and
/// full sharing: a link is its own entry (never its target), a case variant
/// names the same entry, and neither the read-only attribute nor a handle
/// that shares nothing makes one file answer as two.
#[test]
fn entry_file_id_names_a_link_itself_under_minimal_access() {
    let tmp = TempDir::new("win-entry-id");
    let root = tmp.path().join("root");
    std::fs::create_dir_all(root.join("dir")).unwrap();
    std::fs::write(root.join("target.txt"), b"bytes").unwrap();
    let rooted = WinRootedDir::open(&root).unwrap();
    let id = |rel: &str| rooted.entry_file_id(rel).unwrap();

    let target = id("target.txt").expect("file has an identity");
    let dir = id("dir").expect("directory has an identity");
    assert_ne!(dir, target);
    assert_eq!(
        id("TARGET.TXT"),
        Some(target),
        "NTFS opens the case variant"
    );
    assert_eq!(id("DIR"), Some(dir));
    assert_eq!(id("absent"), None);
    let opened = std::fs::File::open(root.join("target.txt")).unwrap();
    assert_eq!(checkpoint_fs::file_id(&opened).unwrap(), target);
    drop(opened);

    // A holder that shares nothing, and the read-only attribute.
    {
        use std::os::windows::fs::OpenOptionsExt;
        let _held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(root.join("target.txt"))
            .unwrap();
        assert_eq!(id("target.txt"), Some(target));
    }
    let mut perms = std::fs::metadata(root.join("target.txt"))
        .unwrap()
        .permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(root.join("target.txt"), perms.clone()).unwrap();
    assert_eq!(id("target.txt"), Some(target));
    perms.set_readonly(false);
    std::fs::set_permissions(root.join("target.txt"), perms).unwrap();

    if super::plant_link(&root.join("target.txt"), &root.join("sym")) {
        let link = id("sym").expect("link has an identity");
        assert_ne!(link, target, "the link was followed");
        assert_eq!(id("SYM"), Some(link));
    }
}
