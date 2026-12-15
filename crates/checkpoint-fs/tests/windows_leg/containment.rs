use super::{
    plant_link, AtomicBool, ByteBudget, Duration, EntryKind, Instant, Ordering, PublishOptions,
    SymlinkOutcome, TempDir, WinRootedDir,
};

#[test]
fn windows_backend_roundtrip_and_publication() {
    let tmp = TempDir::new("win-roundtrip");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();

    // Witness + revalidation (R2).
    assert_eq!(rooted.identity(), rooted.identity());
    rooted.revalidate().unwrap();

    // Durable publication; on NTFS the directory is flushed too (B9: it
    // used to answer `false` for every directory, R5).
    let outcome = rooted
        .durable_write("a/b/c.txt", b"content", PublishOptions::DURABLE)
        .unwrap();
    assert!(outcome.dir_synced);
    let bytes = rooted
        .read_file_bounded("a/b/c.txt", ByteBudget::FILES_CONTENT)
        .unwrap()
        .unwrap();
    assert_eq!(bytes, b"content");

    // Enumeration sees the entry (R3).
    let entries = rooted.read_dir("a/b").unwrap().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "c.txt");
    assert_eq!(entries[0].kind, EntryKind::File);

    // Metadata is lstat-shaped; absent is an answer (C8).
    assert_eq!(
        rooted.metadata("a/b/c.txt").unwrap().unwrap().kind,
        EntryKind::File
    );
    assert_eq!(rooted.metadata("a/b/absent").unwrap(), None);

    // Hostile strings refuse before any syscall (C5/A7).
    for bad in ["../escape", "/abs", "a\\b", "C:/x", "con", "trailing."] {
        let err = rooted.metadata(bad).expect_err("must refuse");
        assert_eq!(err.code, "fs/path-invalid", "for {bad:?}");
    }
}

#[test]
fn root_open_follows_a_directory_symlink_and_refuses_a_file() {
    let tmp = TempDir::new("win-root-open");
    let directory = tmp.path().join("real");
    let link = tmp.path().join("link");
    let file = tmp.path().join("file");
    std::fs::create_dir(&directory).unwrap();
    std::fs::write(&file, b"file").unwrap();

    let err = WinRootedDir::open(&file).err().expect("refuse a file root");
    assert_eq!(err.code, "ENOTDIR");

    match std::os::windows::fs::symlink_dir(&directory, &link) {
        Ok(()) => {}
        Err(err) if err.raw_os_error() == Some(1314) => {
            eprintln!("SKIP-LOUD: ERROR_PRIVILEGE_NOT_HELD — directory symlink unavailable");
            return;
        }
        Err(err) => panic!("directory symlink fixture failed: {err:?}"),
    }
    let through_link = WinRootedDir::open(&link).unwrap();
    let target = WinRootedDir::open(&directory).unwrap();
    assert!(through_link.is_same_directory(&target).unwrap());

    let file_link = tmp.path().join("file-link");
    assert!(plant_link(&file, &file_link));
    let err = WinRootedDir::open(&file_link)
        .err()
        .expect("refuse a root resolving to a file");
    assert_eq!(err.code, "ENOTDIR");
}

#[test]
fn chmod_clears_readonly_when_it_is_the_only_attribute() {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY};

    let tmp = TempDir::new("win-chmod");
    let path = tmp.path().join("plain");
    std::fs::write(&path, b"plain").unwrap();
    // "Not content indexed" too: a file inherits it where the volume has it.
    let cleared = std::process::Command::new("attrib")
        .args(["-A", "-I"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(cleared.status.success(), "{cleared:?}");
    let attributes = || std::fs::metadata(&path).unwrap().file_attributes();
    assert_eq!(attributes(), FILE_ATTRIBUTE_NORMAL);
    let root = WinRootedDir::open(tmp.path()).unwrap();
    root.chmod("plain", 0o466).unwrap().unwrap();
    assert_eq!(attributes(), FILE_ATTRIBUTE_READONLY);
    root.chmod("plain", 0o600).unwrap().unwrap();
    assert_eq!(attributes(), FILE_ATTRIBUTE_NORMAL);
}

#[test]
fn windows_backend_containment_and_effects() {
    let tmp = TempDir::new("win-contain");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    let outside = tmp.path().join("outside.txt");
    std::fs::write(&outside, b"OUTSIDE-SENTINEL").unwrap();
    let outside_dir = tmp.path().join("outside-dir");
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::fs::write(outside_dir.join("inner.txt"), b"INNER-SENTINEL").unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();

    rooted
        .durable_write("plain.txt", b"plain", PublishOptions::ATOMIC_ONLY)
        .unwrap();

    // ---- chmod: read-only surface through a no-follow handle ----
    rooted.chmod("plain.txt", 0o444).unwrap().unwrap();
    assert!(std::fs::symlink_metadata(root_path.join("plain.txt"))
        .unwrap()
        .permissions()
        .readonly());
    rooted.chmod("plain.txt", 0o644).unwrap().unwrap();
    assert!(!std::fs::symlink_metadata(root_path.join("plain.txt"))
        .unwrap()
        .permissions()
        .readonly());
    // chmod of a directory and of an absent path.
    std::fs::create_dir(root_path.join("dir")).unwrap();
    let err = rooted.chmod("dir", 0o755).expect_err("dir refuses");
    assert_eq!(err.code, "fs/type-mismatch");
    assert_eq!(rooted.chmod("absent", 0o644).unwrap(), None);

    // ---- link effects (skip-loud if the OS refuses unprivileged links) ----
    if plant_link(&outside, &root_path.join("points-out")) {
        // A5: target outside the root is stored verbatim...
        let meta = rooted.metadata("points-out").unwrap().unwrap();
        assert_eq!(meta.kind, EntryKind::Symlink);
        // ...but traversal through it is contained (C3).
        let err = rooted
            .read_file_bounded("points-out", ByteBudget::FILES_CONTENT)
            .expect_err("terminal link refuses");
        assert_eq!(err.code, "fs/type-mismatch", "got {err:?}");

        // chmod refuses the terminal link and never touches the target.
        let err = rooted
            .chmod("points-out", 0o444)
            .expect_err("chmod through link");
        assert_eq!(err.code, "fs/type-mismatch");
        assert!(
            !std::fs::symlink_metadata(&outside)
                .unwrap()
                .permissions()
                .readonly(),
            "chmod escaped through the link"
        );

        // Symlinked parent: no effect acts THROUGH it.
        assert!(plant_link(&outside_dir, &root_path.join("hop")));
        let err = rooted
            .create_symlink("hop/planted", "whatever")
            .expect_err("symlinked parent refuses");
        assert_eq!(err.code, "fs/type-mismatch", "got {err:?}");
        assert!(!outside_dir.join("planted").exists());
        let err = rooted
            .read_file_bounded("hop/inner.txt", ByteBudget::FILES_CONTENT)
            .expect_err("read through symlinked parent refuses");
        assert_eq!(err.code, "fs/type-mismatch", "got {err:?}");
        assert_eq!(
            std::fs::read(outside_dir.join("inner.txt")).unwrap(),
            b"INNER-SENTINEL"
        );

        // create_symlink: Created / Replaced / dir-refusal.
        let outcome = rooted.create_symlink("fresh", "some-target").unwrap();
        assert_eq!(outcome, SymlinkOutcome::Created);
        assert_eq!(
            std::fs::read_link(root_path.join("fresh")).unwrap(),
            std::path::Path::new("some-target")
        );
        let outcome = rooted.create_symlink("plain.txt", "new-target").unwrap();
        assert_eq!(
            outcome,
            SymlinkOutcome::Replaced {
                replaced: EntryKind::File
            }
        );
        let err = rooted
            .create_symlink("dir", "target")
            .expect_err("dir refuses");
        assert_eq!(err.code, "fs/type-mismatch");
        assert!(root_path.join("dir").is_dir());

        // A link whose target points outside is created and never followed.
        rooted
            .create_symlink("escape-link", outside.to_str().unwrap())
            .unwrap();
        let err = rooted
            .read_file_bounded("escape-link", ByteBudget::FILES_CONTENT)
            .expect_err("escape link traversal refuses");
        assert_eq!(err.code, "fs/type-mismatch");
        assert_eq!(std::fs::read(&outside).unwrap(), b"OUTSIDE-SENTINEL");
    }
}

#[test]
fn windows_backend_replacement_race_never_follows() {
    let tmp = TempDir::new("win-race");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    let outside = tmp.path().join("outside");
    std::fs::write(&outside, b"sentinel").unwrap();
    if !plant_link(&outside, &root_path.join("probe")) {
        return; // skip-loud already printed; non-link legs ran in the other tests
    }
    let _ = std::fs::remove_file(root_path.join("probe"));

    let stop = AtomicBool::new(false);
    let victim = root_path.join("victim");
    std::thread::scope(|s| {
        let stop = &stop;
        let outside = &outside;
        let victim = victim.as_path();
        let attacker = s.spawn(move || {
            let mut flip = false;
            while !stop.load(Ordering::Relaxed) {
                let _ = std::fs::remove_file(victim);
                if flip {
                    if std::os::windows::fs::symlink_file(outside, victim).is_err() {
                        let _ = std::fs::write(victim, b"plain");
                    }
                } else {
                    let _ = std::fs::write(victim, b"plain");
                }
                flip = !flip;
            }
        });
        let deadline = Instant::now() + Duration::from_millis(400);
        let mut applied = 0u64;
        while Instant::now() < deadline {
            let rooted = WinRootedDir::open(&root_path).unwrap();
            match rooted.chmod("victim", 0o644) {
                Ok(Some(())) => applied += 1,
                Ok(None) => {}
                Err(e) => assert!(
                    e.code == "fs/type-mismatch" || e.kind == checkpoint_format::ErrorKind::Io,
                    "illegal outcome: {e:?}"
                ),
            }
        }
        stop.store(true, Ordering::Relaxed);
        attacker.join().unwrap();
        assert!(applied > 0, "the race never applied once");
    });
    assert!(
        !std::fs::symlink_metadata(&outside)
            .unwrap()
            .permissions()
            .readonly(),
        "chmod escaped through a planted link"
    );
}

/// A link whose target is an existing DIRECTORY must be created with the
/// directory flag, or win32 makes a file-kind link that does not traverse
/// (docs/HAZARDS.md H182). Note that `std::fs::metadata(link).is_dir()` follows
/// the target even on a file-kind link, so each case asserts the reparse point's
/// own `is_symlink_dir()` bit as well as traversal where NTFS resolves the target.
#[test]
fn symlink_to_an_existing_directory_is_a_directory_link() {
    use std::os::windows::fs::FileTypeExt;

    let tmp = TempDir::new("win-dirlink");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(root_path.join("real-dir")).unwrap();
    std::fs::write(root_path.join("real-dir").join("inner.txt"), b"inner").unwrap();
    std::fs::create_dir_all(root_path.join("a").join("b")).unwrap();
    std::fs::write(root_path.join("a").join("b").join("leaf.txt"), b"leaf").unwrap();
    std::fs::create_dir_all(root_path.join("nested")).unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();

    // Probe privilege with a throwaway file link; skip LOUDLY like the rest.
    if !plant_link(
        std::path::Path::new("probe-target"),
        &root_path.join("probe"),
    ) {
        return;
    }

    // Bare one-component target (resolved through the handle).
    rooted.create_symlink("dir-link", "real-dir").unwrap();
    let dir_link = root_path.join("dir-link");
    assert!(
        std::fs::symlink_metadata(&dir_link)
            .unwrap()
            .file_type()
            .is_symlink_dir(),
        "single-component target to a directory must be a directory symlink"
    );
    assert_eq!(std::fs::read(dir_link.join("inner.txt")).unwrap(), b"inner");

    // `..`-relative target (resolved lexically against the verbatim parent).
    rooted
        .create_symlink("nested/up-link", "..\\real-dir")
        .unwrap();
    let up_link = root_path.join("nested").join("up-link");
    assert!(
        std::fs::symlink_metadata(&up_link)
            .unwrap()
            .file_type()
            .is_symlink_dir(),
        "`..\\real-dir` must be a directory symlink, not a file link"
    );
    assert_eq!(std::fs::read(up_link.join("inner.txt")).unwrap(), b"inner");
    assert_eq!(std::fs::read_dir(&up_link).unwrap().count(), 1);

    // Bare `..` and `.` targets.
    rooted.create_symlink("nested/parent-link", "..").unwrap();
    let parent_link = root_path.join("nested").join("parent-link");
    assert!(
        std::fs::symlink_metadata(&parent_link)
            .unwrap()
            .file_type()
            .is_symlink_dir(),
        "`..` must be a directory symlink"
    );
    assert_eq!(
        std::fs::read(parent_link.join("real-dir").join("inner.txt")).unwrap(),
        b"inner"
    );

    rooted.create_symlink("nested/dot-link", ".").unwrap();
    assert!(
        std::fs::symlink_metadata(root_path.join("nested").join("dot-link"))
            .unwrap()
            .file_type()
            .is_symlink_dir(),
        "`.` must be a directory symlink"
    );

    // Multi-component relative targets with `\` and with POSIX `/`.
    rooted.create_symlink("sub-win-link", "a\\b").unwrap();
    let sub_win = root_path.join("sub-win-link");
    assert!(
        std::fs::symlink_metadata(&sub_win)
            .unwrap()
            .file_type()
            .is_symlink_dir(),
        "`a\\b` must be a directory symlink"
    );
    assert_eq!(std::fs::read(sub_win.join("leaf.txt")).unwrap(), b"leaf");

    // Relative targets using POSIX `/` get the directory-link flag, though
    // Windows NTFS may still refuse to traverse a relative symlink whose
    // stored target contains `/` rather than `\`.
    for (rel, link, target) in [
        ("sub-posix-link", root_path.join("sub-posix-link"), "a/b"),
        (
            "nested/up-posix-link",
            root_path.join("nested").join("up-posix-link"),
            "../real-dir",
        ),
    ] {
        rooted.create_symlink(rel, target).unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink_dir(),
            "{target:?} must be created with SYMBOLIC_LINK_FLAG_DIRECTORY"
        );
        assert_eq!(
            std::fs::read_link(&link).unwrap().as_os_str(),
            std::ffi::OsStr::new(target),
            "target must stay verbatim"
        );
    }

    // Absolute directory target, and a plain absolute target with a trailing
    // period (Win32 strips the trailing dot during lookup; keeping `Path::join`
    // for non-plain-relative targets preserves that normalization).
    let abs_dir = root_path.join("real-dir");
    rooted
        .create_symlink("abs-dir-link", abs_dir.to_str().unwrap())
        .unwrap();
    let abs_link = root_path.join("abs-dir-link");
    assert!(
        std::fs::symlink_metadata(&abs_link)
            .unwrap()
            .file_type()
            .is_symlink_dir(),
        "absolute directory target must be a directory symlink"
    );
    assert_eq!(std::fs::read(abs_link.join("inner.txt")).unwrap(), b"inner");

    let plain_abs_dir = checkpoint_fs::ntfs::canonicalize_plain(&abs_dir).unwrap();
    assert!(
        !plain_abs_dir.to_string_lossy().starts_with(r"\\?\"),
        "expected plain absolute path: {}",
        plain_abs_dir.display()
    );
    let trailing_dot_target = format!("{}.", plain_abs_dir.display());
    rooted
        .create_symlink("abs-trailing-dot-dir-link", &trailing_dot_target)
        .unwrap();
    let abs_dot_link = root_path.join("abs-trailing-dot-dir-link");
    assert!(
        std::fs::symlink_metadata(&abs_dot_link)
            .unwrap()
            .file_type()
            .is_symlink_dir(),
        "plain absolute target with a trailing dot ({trailing_dot_target:?}) must be a directory symlink"
    );

    // Drive-relative target (`D:src` or `C:src`) where the link's parent is
    // not the process's working directory and the target resolves to a
    // directory from the current directory on that drive: keeps main's exact
    // `Path::join` kind lookup without touching process-global cwd.
    let cwd = checkpoint_fs::ntfs::canonicalize_plain(&std::env::current_dir().unwrap()).unwrap();
    let cwd_drive = cwd
        .components()
        .next()
        .and_then(|component| match component {
            std::path::Component::Prefix(prefix) => Some(prefix.kind()),
            _ => None,
        })
        .and_then(|kind| match kind {
            std::path::Prefix::Disk(drive) => Some(drive as char),
            _ => None,
        });
    if let Some(drive_char) = cwd_drive {
        let nested_dir = root_path.join("nested");
        let cwd_dir = std::fs::read_dir(&cwd)
            .unwrap()
            .filter_map(Result::ok)
            .find_map(|entry| {
                let is_dir = entry.file_type().is_ok_and(|ft| ft.is_dir());
                let name = entry.file_name().into_string().ok()?;
                (is_dir && !name.starts_with('.') && !nested_dir.join(&name).exists())
                    .then_some(name)
            })
            .expect("process cwd has a non-dot subdirectory absent from nested");
        let drive_rel = format!("{drive_char}:{cwd_dir}");
        assert!(
            std::fs::metadata(&drive_rel).is_ok_and(|m| m.is_dir()),
            "premise: {drive_rel:?} resolves to a directory from {}",
            cwd.display()
        );
        rooted
            .create_symlink("nested/drive-rel-dir-link", &drive_rel)
            .unwrap();
        let drive_rel_link = nested_dir.join("drive-rel-dir-link");
        assert!(
            std::fs::symlink_metadata(&drive_rel_link)
                .unwrap()
                .file_type()
                .is_symlink_dir(),
            "drive-relative target {drive_rel:?} must get the same directory kind as main"
        );
    } else {
        eprintln!(
            "SKIP-LOUD: process cwd {} has no drive letter; drive-relative symlink check skipped",
            cwd.display()
        );
    }

    // Multi-component file and dangling targets must stay file-kind symlinks.
    rooted
        .create_symlink("nested/file-up-link", "..\\real-dir\\inner.txt")
        .unwrap();
    let file_up = root_path.join("nested").join("file-up-link");
    assert!(
        std::fs::symlink_metadata(&file_up)
            .unwrap()
            .file_type()
            .is_symlink_file(),
        "multi-component target to a regular file must be a file symlink"
    );
    assert_eq!(std::fs::read(&file_up).unwrap(), b"inner");

    rooted
        .create_symlink("nested/missing-up-link", "..\\no-such-dir")
        .unwrap();
    assert!(
        std::fs::symlink_metadata(root_path.join("nested").join("missing-up-link"))
            .unwrap()
            .file_type()
            .is_symlink_file(),
        "dangling multi-component target must keep the file-kind default"
    );
}

/// The no-cross-mount open on Windows is the no-reparse open: a junction (the
/// reparse point a volume mount point is made of) is refused where a real
/// directory is entered, and nothing behind it is touched. Junctions need no
/// privilege (`mklink /J`); if even that fails the skip is loud.
#[test]
fn the_no_cross_mount_open_refuses_a_junction_and_enters_a_real_directory() {
    let tmp = TempDir::new("win-noxdev");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(root_path.join("real")).unwrap();
    let outside_dir = tmp.path().join("outside-dir");
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::fs::write(outside_dir.join("inner.txt"), b"INNER-SENTINEL").unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();

    rooted.open_child_root_no_xdev("real").unwrap();

    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(root_path.join("jct"))
        .arg(&outside_dir)
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false);
    if !made {
        eprintln!("SKIP-LOUD: could not create a junction; the junction leg was not executed");
        return;
    }
    rooted
        .open_child_root_no_xdev("jct")
        .err()
        .expect("a junction is refused, never entered");
    let through_junction = WinRootedDir::open(&root_path.join("jct")).unwrap();
    let target = WinRootedDir::open(&outside_dir).unwrap();
    assert!(through_junction.is_same_directory(&target).unwrap());
    assert_eq!(
        std::fs::read(outside_dir.join("inner.txt")).unwrap(),
        b"INNER-SENTINEL"
    );
}

/// The store lock's guard file is claimed with `create_file_exclusive_durable`
/// and then described through the handle that created it. A creation handle
/// without `FILE_READ_ATTRIBUTES` made `File::metadata` fail with
/// ERROR_ACCESS_DENIED, so every store write refused (`EACCES`, "inspect
/// exclusive file") on Windows.
#[test]
fn an_exclusive_claim_can_describe_the_file_it_just_created() {
    let tmp = TempDir::new("win-exclusive-claim");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();

    let _witness = rooted
        .create_file_exclusive_durable("lock.guard", b"abc")
        .expect("the claim must succeed")
        .expect("the name was absent, so the claim is ours");
    // A second claim of the same name loses, as an answer and not an error.
    assert!(rooted
        .create_file_exclusive_durable("lock.guard", b"abc")
        .unwrap()
        .is_none());
}

#[test]
fn append_refuses_a_regular_file_with_an_outside_hard_link() {
    let tmp = TempDir::new("append-hardlink");
    let root = tmp.path().join("root");
    std::fs::create_dir(&root).unwrap();
    let outside = tmp.path().join("outside");
    std::fs::write(&outside, b"original").unwrap();
    std::fs::hard_link(&outside, root.join("log")).unwrap();
    let authority = WinRootedDir::open(&root).unwrap();

    assert_eq!(
        authority.check_append_target("log").unwrap_err().code,
        "fs/type-mismatch"
    );
    assert_eq!(
        authority
            .append_regular_file("log", b"extra", true)
            .unwrap_err()
            .code,
        "fs/type-mismatch"
    );
    assert_eq!(std::fs::read(&outside).unwrap(), b"original");
}
