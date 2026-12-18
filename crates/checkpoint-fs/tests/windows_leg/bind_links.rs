//! HAZARDS W26: a bind link (Windows 11 24H2) is not a reparse point, so
//! `OBJ_DONT_REPARSE` does not refuse it. The backend checks every entry it
//! opens by name, and the root, against the held directory's own names: a
//! crossing is `fs/mount-boundary`, and nothing behind it is read, written
//! or deleted. W27: a junction is unlinked as a link.
//!
//! The bind-link legs need an elevated token (the CI runner has one); without
//! one they print SKIP-LOUD, which the CI log check refuses.

use super::short_names::short_name;
use super::support::bindlink::bind_or_skip;
use super::{ByteBudget, PublishOptions, TempDir, WinRootedDir};

fn tree(tmp: &TempDir) -> (std::path::PathBuf, std::path::PathBuf) {
    let root = tmp.path().join("root");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(root.join("own")).unwrap();
    std::fs::write(root.join("own").join("a.txt"), b"own").unwrap();
    std::fs::create_dir_all(outside.join("sub")).unwrap();
    std::fs::write(outside.join("sentinel.txt"), b"OUTSIDE").unwrap();
    std::fs::write(outside.join("sub").join("deep.txt"), b"DEEP").unwrap();
    (root, outside)
}

fn outside_intact(outside: &std::path::Path) {
    assert_eq!(
        std::fs::read(outside.join("sentinel.txt")).unwrap(),
        b"OUTSIDE"
    );
    assert_eq!(
        std::fs::read(outside.join("sub").join("deep.txt")).unwrap(),
        b"DEEP"
    );
}

#[test]
fn a_directory_bind_link_is_a_mount_boundary_and_nothing_behind_it_is_touched() {
    for merged in [false, true] {
        let tmp = TempDir::new("bindlink-dir");
        let (root, outside) = tree(&tmp);
        std::fs::create_dir(root.join("bl")).unwrap();
        let Some(_link) = bind_or_skip(&root.join("bl"), &outside, merged) else {
            return;
        };
        // The plain view goes through: this is the crossing.
        assert_eq!(
            std::fs::read(root.join("bl").join("sentinel.txt")).unwrap(),
            b"OUTSIDE"
        );

        let rooted = WinRootedDir::open(&root).unwrap();
        // The tree's own entries, and a second hard link to one, still open.
        std::fs::hard_link(
            root.join("own").join("a.txt"),
            root.join("own").join("b.txt"),
        )
        .unwrap();
        for own in ["own/a.txt", "own/b.txt"] {
            assert_eq!(
                rooted
                    .read_file_bounded(own, ByteBudget::FILES_CONTENT)
                    .unwrap()
                    .unwrap(),
                b"own"
            );
        }
        let codes = [
            rooted.metadata("bl").map(drop).unwrap_err().code,
            rooted.read_dir("bl").map(drop).unwrap_err().code,
            rooted
                .read_file_bounded("bl/sentinel.txt", ByteBudget::FILES_CONTENT)
                .map(drop)
                .unwrap_err()
                .code,
            rooted.remove_entry("bl/sentinel.txt").unwrap_err().code,
            rooted
                .remove_entry_no_xdev("bl/sub/deep.txt")
                .unwrap_err()
                .code,
            rooted
                .durable_write("bl/new.txt", b"x", PublishOptions::DURABLE)
                .map(drop)
                .unwrap_err()
                .code,
            rooted.open_child_root("bl").map(drop).unwrap_err().code,
        ];
        for code in codes {
            assert_eq!(code, "fs/mount-boundary", "merged={merged}");
        }
        outside_intact(&outside);
        assert!(!outside.join("new.txt").exists());
    }
}

#[test]
fn a_file_bind_link_is_a_mount_boundary_and_its_backing_file_is_untouched() {
    let tmp = TempDir::new("bindlink-file");
    let (root, outside) = tree(&tmp);
    std::fs::write(root.join("virt.txt"), b"placeholder").unwrap();
    let Some(_link) = bind_or_skip(&root.join("virt.txt"), &outside.join("sentinel.txt"), false)
    else {
        return;
    };
    assert_eq!(std::fs::read(root.join("virt.txt")).unwrap(), b"OUTSIDE");

    let rooted = WinRootedDir::open(&root).unwrap();
    for code in [
        rooted.metadata("virt.txt").map(drop).unwrap_err().code,
        rooted
            .read_file_bounded("virt.txt", ByteBudget::FILES_CONTENT)
            .map(drop)
            .unwrap_err()
            .code,
        rooted.remove_entry("virt.txt").unwrap_err().code,
        rooted
            .durable_write("virt.txt", b"overwritten", PublishOptions::DURABLE)
            .map(drop)
            .unwrap_err()
            .code,
        rooted.chmod("virt.txt", 0o444).map(drop).unwrap_err().code,
    ] {
        assert_eq!(code, "fs/mount-boundary");
    }
    outside_intact(&outside);
    assert!(!std::fs::metadata(outside.join("sentinel.txt"))
        .unwrap()
        .permissions()
        .readonly());
}

#[test]
fn a_root_that_is_a_bind_link_is_refused_at_open() {
    let tmp = TempDir::new("bindlink-root");
    let (_, outside) = tree(&tmp);
    let virtual_root = tmp.path().join("virtual-root");
    std::fs::create_dir(&virtual_root).unwrap();
    let Some(_link) = bind_or_skip(&virtual_root, &outside, false) else {
        return;
    };
    // The backing is a sibling in the same directory: identity alone (a link
    // in the parent) would accept it; its link is under another name.
    let err = WinRootedDir::open(&virtual_root).err().expect("refused");
    assert_eq!(err.code, "fs/mount-boundary", "{}", err.message);
    // A root BELOW a bind link is that directory itself, as a root below a
    // junction is (the root's path may pass through links; nothing below the
    // root may): it opens, and it is the backing's own `sub`.
    let below = WinRootedDir::open(&virtual_root.join("sub")).unwrap();
    assert_eq!(
        below
            .read_file_bounded("deep.txt", ByteBudget::FILES_CONTENT)
            .unwrap()
            .unwrap(),
        b"DEEP"
    );
    outside_intact(&outside);
}

/// The root check derives the parent from the opened handle: a volume's root
/// directory (no parent) and a relative root open as before.
#[test]
fn a_volume_root_and_a_relative_root_still_open() {
    let drive = std::env::temp_dir()
        .components()
        .next()
        .map(|prefix| {
            std::path::PathBuf::from(format!("{}\\", prefix.as_os_str().to_string_lossy()))
        })
        .unwrap();
    WinRootedDir::open(&drive).unwrap();
    WinRootedDir::open(std::path::Path::new(".")).unwrap();
}

/// W27: a junction or a directory symbolic link is removed as the link it
/// is, by both unlinks (the open used to refuse it as a directory, so a failed
/// `ws new`'s staging cleanup could not remove one); its target is untouched,
/// and a real directory is still refused.
#[test]
fn a_junction_is_unlinked_as_a_link_and_a_directory_is_still_refused() {
    type Unlink = fn(&WinRootedDir, &str) -> Result<(), checkpoint_format::CheckpointError>;
    let unlinks: [(&str, Unlink); 2] = [
        ("remove_entry", |rooted, name| rooted.remove_entry(name)),
        ("remove_entry_no_xdev", |rooted, name| {
            rooted.remove_entry_no_xdev(name)
        }),
    ];
    for (which, unlink) in unlinks {
        let tmp = TempDir::new("junction-unlink");
        let (root, outside) = tree(&tmp);
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(root.join("jn"))
            .arg(&outside)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        let symlink = match std::os::windows::fs::symlink_dir(&outside, root.join("dl")) {
            Ok(()) => true,
            Err(e) if e.raw_os_error() == Some(1314) => {
                eprintln!(
                    "SKIP-LOUD: ERROR_PRIVILEGE_NOT_HELD: no directory symbolic link; the \
                     {which} symlink leg did not run"
                );
                false
            }
            Err(e) => panic!("directory symlink: {e:?}"),
        };
        let rooted = WinRootedDir::open(&root).unwrap();
        unlink(&rooted, "jn").unwrap_or_else(|e| panic!("{which} jn: {} {}", e.code, e.message));
        assert!(
            std::fs::symlink_metadata(root.join("jn")).is_err(),
            "{which}"
        );
        if symlink {
            unlink(&rooted, "dl")
                .unwrap_or_else(|e| panic!("{which} dl: {} {}", e.code, e.message));
            assert!(
                std::fs::symlink_metadata(root.join("dl")).is_err(),
                "{which}"
            );
        }
        outside_intact(&outside);

        let err = unlink(&rooted, "own").unwrap_err();
        assert_eq!(err.code, "fs/type-mismatch", "{which}: {}", err.message);
        assert!(root.join("own").join("a.txt").exists(), "{which}");
    }
}

/// W26 across volumes: every NTFS volume's root directory is file 5, so a
/// bind link to another volume is told apart by the volume serial, which the
/// filter does not virtualize (measured: a handle through a link on E: to a
/// directory on C: reports C:'s serial). Needs a second local volume: on the
/// CI runner the build directory (D:) and TEMP (C:); elsewhere
/// `CKPT_TEST_OTHER_VOLUME_DIR` names a scratch directory on another volume.
#[test]
fn a_bind_link_to_another_volume_is_a_mount_boundary() {
    let volume_of = |path: &std::path::Path| {
        path.components()
            .next()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_uppercase())
    };
    let temp_volume = volume_of(&std::env::temp_dir());
    let other = std::env::var_os("CKPT_TEST_OTHER_VOLUME_DIR")
        .map(std::path::PathBuf::from)
        .into_iter()
        .chain(std::iter::once(std::path::PathBuf::from(env!(
            "CARGO_TARGET_TMPDIR"
        ))))
        .find(|dir| volume_of(dir) != temp_volume);
    let Some(other) = other else {
        eprintln!(
            "SKIP-LOUD: no directory on a volume other than TEMP's (set \
             CKPT_TEST_OTHER_VOLUME_DIR); the cross-volume bind-link leg did not run"
        );
        return;
    };
    let tmp = TempDir::new("bindlink-volume");
    let root = tmp.path().join("root");
    std::fs::create_dir_all(root.join("bl")).unwrap();
    std::fs::write(root.join("f.txt"), b"placeholder").unwrap();
    let outside = other.join(format!("ckpt-bindlink-volume-{}", std::process::id()));
    struct Remove(std::path::PathBuf);
    impl Drop for Remove {
        fn drop(&mut self) {
            let _ = checkpoint_testdir::remove_tree(&self.0);
        }
    }
    std::fs::create_dir_all(outside.join("sub")).unwrap();
    let _remove = Remove(outside.clone());
    std::fs::write(outside.join("sentinel.txt"), b"OUTSIDE").unwrap();
    std::fs::write(outside.join("sub").join("deep.txt"), b"DEEP").unwrap();
    std::fs::write(outside.join("f.txt"), b"OUTSIDE-FILE").unwrap();
    // Dropped (links removed) before `_remove` and `tmp`.
    let Some(_dir_link) = bind_or_skip(&root.join("bl"), &outside, false) else {
        return;
    };
    let Some(_file_link) = bind_or_skip(&root.join("f.txt"), &outside.join("f.txt"), false) else {
        return;
    };
    assert_eq!(
        std::fs::read(root.join("bl").join("sentinel.txt")).unwrap(),
        b"OUTSIDE"
    );
    let rooted = WinRootedDir::open(&root).unwrap();
    let codes = [
        rooted.metadata("bl").map(drop).unwrap_err().code,
        rooted.read_dir("bl").map(drop).unwrap_err().code,
        rooted.open_child_root("bl").map(drop).unwrap_err().code,
        rooted.remove_entry("bl/sentinel.txt").unwrap_err().code,
        rooted.metadata("f.txt").map(drop).unwrap_err().code,
        rooted.remove_entry("f.txt").unwrap_err().code,
        WinRootedDir::open(&root.join("bl"))
            .map(drop)
            .unwrap_err()
            .code,
    ];
    for code in codes {
        assert_eq!(code, "fs/mount-boundary");
    }
    outside_intact(&outside);
    assert_eq!(
        std::fs::read(outside.join("f.txt")).unwrap(),
        b"OUTSIDE-FILE"
    );
}

/// W26 and 8.3 names (Neon, #146): a bind link to a SIBLING, opened by the
/// link's own short name, is refused. The filter does not rewrite the short
/// name the opened entry answers (measured: the backing's own, or none), so
/// the link's short name matches neither the backing's link nor its short
/// name.
#[test]
fn a_sibling_bind_link_opened_by_its_short_name_is_refused() {
    let tmp = TempDir::new("bindlink-short");
    let p = tmp.path().join("P");
    let outside = p.join("outside long name");
    let virtual_dir = p.join("virtual-root long name");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(&virtual_dir).unwrap();
    std::fs::write(outside.join("sentinel.txt"), b"SIBLING").unwrap();
    // Short names first: once the link exists, its path shows the backing.
    let Some(_) = short_name(&outside, "OUTSID~1") else {
        return;
    };
    let Some(short) = short_name(&virtual_dir, "VIRTUA~1") else {
        return;
    };
    let Some(_link) = bind_or_skip(&virtual_dir, &outside, false) else {
        return;
    };
    assert_eq!(
        std::fs::read(p.join(&short).join("sentinel.txt")).unwrap(),
        b"SIBLING"
    );
    let rooted = WinRootedDir::open(&p).unwrap();
    let codes = [
        rooted.metadata(&short).map(drop).unwrap_err().code,
        rooted
            .metadata("virtual-root long name")
            .map(drop)
            .unwrap_err()
            .code,
        rooted.open_child_root(&short).map(drop).unwrap_err().code,
        rooted
            .read_file_bounded(&format!("{short}/sentinel.txt"), ByteBudget::FILES_CONTENT)
            .map(drop)
            .unwrap_err()
            .code,
        rooted
            .remove_entry(&format!("{short}/sentinel.txt"))
            .unwrap_err()
            .code,
        rooted.remove_entry(&short).unwrap_err().code,
    ];
    for code in codes {
        assert_eq!(code, "fs/mount-boundary");
    }
    assert_eq!(
        std::fs::read(outside.join("sentinel.txt")).unwrap(),
        b"SIBLING"
    );
}

/// W26 and 8.3 names (Neon, #146): a file outside the tree with a hard link
/// inside it, and a bind link in the tree named as the OUTSIDE link's short
/// name. Through the bind link the file answers that short name (it is the
/// short name of the link the handle was opened through, measured) and its
/// link list names the tree's directory (the inside hard link): a check that
/// took any short name would unlink the outside link. The short name counts
/// only for an entry with one link.
#[test]
fn a_bind_link_named_as_a_hard_linked_files_outside_short_name_is_refused() {
    let tmp = TempDir::new("bindlink-hardlink-short");
    let p = tmp.path().join("P");
    let q = tmp.path().join("Q");
    std::fs::create_dir_all(&p).unwrap();
    std::fs::create_dir_all(&q).unwrap();
    let target = q.join("outside_long_name.txt");
    std::fs::write(&target, b"OUTSIDE").unwrap();
    let Some(short) = short_name(&target, "OUTSID~1.TXT") else {
        return;
    };
    std::fs::hard_link(&target, p.join("local_name.txt")).unwrap();
    std::fs::write(p.join(&short), b"placeholder").unwrap();
    let Some(_link) = bind_or_skip(&p.join(&short), &target, false) else {
        return;
    };
    assert_eq!(std::fs::read(p.join(&short)).unwrap(), b"OUTSIDE");
    let rooted = WinRootedDir::open(&p).unwrap();
    let codes = [
        rooted.metadata(&short).map(drop).unwrap_err().code,
        rooted
            .read_file_bounded(&short, ByteBudget::FILES_CONTENT)
            .map(drop)
            .unwrap_err()
            .code,
        rooted.remove_entry(&short).unwrap_err().code,
    ];
    for code in codes {
        assert_eq!(code, "fs/mount-boundary");
    }
    assert_eq!(std::fs::read(&target).unwrap(), b"OUTSIDE");
    // The tree's own hard link to the same file is still its own.
    assert_eq!(
        rooted
            .read_file_bounded("local_name.txt", ByteBudget::FILES_CONTENT)
            .unwrap()
            .unwrap(),
        b"OUTSIDE"
    );
}
