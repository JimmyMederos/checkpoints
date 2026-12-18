use super::*;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

struct Temp(PathBuf);

impl Temp {
    fn new(label: &str) -> Temp {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-ws-delete-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Temp(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

#[test]
fn ignored_only_frees_the_ignored_roots_and_leaves_everything_else() {
    let temp = Temp::new("ignored-only");
    let root = temp.path().join("tree");
    for (rel, body) in [
        ("src/lib.rs", "pub fn a() {}\n"),
        ("notes.md", "notes\n"),
        ("target/debug/app", "binary"),
        ("target/debug/deps/x.rlib", "rlib"),
        ("crates/a/target/b.o", "object"),
        ("crates/a/src/lib.rs", "fn b() {}\n"),
        (".git/HEAD", "ref: refs/heads/main\n"),
        (".checkpoint-workspace", "{}"),
        ("build.log", "log"),
    ] {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    std::fs::create_dir_all(root.join("empty-project-dir")).unwrap();
    let full = Known {
        files: HashMap::from([(
            "src/lib.rs".to_string(),
            Witness::Content {
                hash: "not consulted".to_string(),
                size: 0,
            },
        )]),
        ignored: ["target", "crates/a/target", "build.log"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        protected: [".git".to_string()].into_iter().collect(),
        unrestricted: false,
        only_ignored: false,
        selected: None,
    };
    let dir = PlatformRootedDir::open(&root).unwrap();
    let mut gate_asked = false;
    let mut removed = Removed::default();
    let mut gate = || {
        gate_asked = true;
        Ok(())
    };
    let known = full.ignored_only();
    remove_known_gated(&dir, &known, &mut |_| {}, &mut gate, &mut removed).unwrap();
    assert!(
        !gate_asked,
        "the repository is not touched, so its gate is not asked"
    );
    assert_eq!(removed.files, 4, "{removed:?}");
    assert_eq!(removed.bytes, 6 + 4 + 6 + 3);
    for gone in ["target", "crates/a/target", "build.log"] {
        assert!(!root.join(gone).exists(), "{gone} should be freed");
    }
    for kept in [
        "src/lib.rs",
        "notes.md",
        "crates/a/src/lib.rs",
        ".git/HEAD",
        ".checkpoint-workspace",
        "empty-project-dir",
        "crates/a",
    ] {
        assert!(root.join(kept).exists(), "{kept} must stay");
    }
}

/// Review: ignored-only never changes a project directory's mode (they
/// are not in the rescue, H10). An ignored root it cannot reach without
/// that stops the walk instead.
#[test]
fn ignored_only_never_changes_a_project_directorys_mode() {
    let temp = Temp::new("ignored-only-mode");
    let root = temp.path().join("tree");
    std::fs::create_dir_all(root.join("locked/target")).unwrap();
    std::fs::write(root.join("locked/target/x.o"), "o").unwrap();
    std::fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o500)).unwrap();
    let full = Known {
        ignored: ["locked/target".to_string()].into_iter().collect(),
        ..Known::default()
    };
    let dir = PlatformRootedDir::open(&root).unwrap();
    let result = remove_known(&dir, &full.ignored_only(), &mut |_| {});
    let mode = std::fs::metadata(root.join("locked"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    std::fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(mode, 0o500, "the project directory's mode is untouched");
    // Its contents could go (`target/` itself is writable), but removing
    // `target/` from the read-only project directory needs a chmod the
    // walk will not make: it stops there instead.
    assert!(
        result.is_err(),
        "the walk stops rather than chmod: {result:?}"
    );
    assert!(root.join("locked/target").is_dir());
}

#[test]
fn ignored_only_still_refuses_a_repository_that_appeared_inside_an_ignored_root() {
    let temp = Temp::new("ignored-only-repo");
    let root = temp.path().join("tree");
    std::fs::create_dir_all(root.join("target/vendored/.git")).unwrap();
    std::fs::write(root.join("target/vendored/.git/HEAD"), "x").unwrap();
    std::fs::write(root.join("keep.txt"), "x").unwrap();
    let full = Known {
        ignored: ["target".to_string()].into_iter().collect(),
        ..Known::default()
    };
    let dir = PlatformRootedDir::open(&root).unwrap();
    let err = remove_known(&dir, &full.ignored_only(), &mut |_| {}).unwrap_err();
    assert_eq!(err.code, "ws/changed-after-verify", "{}", err.message);
    assert!(root.join("target/vendored/.git/HEAD").exists());
    assert!(root.join("keep.txt").exists());
}

#[test]
fn it_empties_a_tree_counts_what_it_removed_and_leaves_the_root() {
    let temp = Temp::new("tree");
    let root = temp.path().join("tree");
    std::fs::create_dir_all(root.join("a/b/c")).unwrap();
    std::fs::write(root.join("a/b/c/deep.txt"), b"12345").unwrap();
    std::fs::write(root.join("a/top.txt"), b"123").unwrap();
    std::fs::write(root.join("root.txt"), b"1").unwrap();
    std::fs::create_dir(root.join("empty")).unwrap();
    let dir = PlatformRootedDir::open(&root).unwrap();
    let mut seen = Vec::new();
    let removed = remove_contents(&dir, &mut |n| seen.push(n)).unwrap();
    assert_eq!(removed.files, 3);
    assert_eq!(removed.dirs, 4);
    assert_eq!(removed.bytes, 9);
    assert_eq!(seen.first(), Some(&1));
    assert_eq!(seen.last(), Some(&7));
    assert!(root.is_dir());
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
}

#[test]
fn a_directory_on_another_volume_is_never_entered_and_fails_the_delete() {
    // A real mount needs root, so the comparison is injected at the
    // authority level: the directory named `mnt` is reported as a
    // different volume. The descent, the refusal and the guarantee that
    // nothing inside is touched are the real code.
    use std::os::unix::fs::MetadataExt;
    let temp = Temp::new("mount");
    let root = temp.path().join("tree");
    std::fs::create_dir_all(root.join("a/mnt/deeper")).unwrap();
    std::fs::write(root.join("a/mnt/keep.txt"), b"not ours").unwrap();
    std::fs::write(root.join("a/mnt/deeper/keep2.txt"), b"not ours either").unwrap();
    std::fs::write(root.join("a/ours.txt"), b"ours").unwrap();
    let foreign = std::fs::metadata(root.join("a/mnt")).unwrap().ino();
    let dir = PlatformRootedDir::open(&root).unwrap();
    let err = remove_contents_with(&dir, &mut |_| {}, &|_, child| {
        child.inode != u128::from(foreign)
    })
    .unwrap_err();
    assert_eq!(err.code, "ws/delete-failed");
    assert!(err.message.contains("a/mnt"), "{}", err.message);
    assert!(err.message.contains("mount point"), "{}", err.message);
    assert_eq!(
        std::fs::read(root.join("a/mnt/keep.txt")).unwrap(),
        b"not ours"
    );
    assert!(root.join("a/mnt/deeper/keep2.txt").exists());
    // The production comparison (device equality) finds nothing odd
    // here and deletes everything.
    remove_contents(&dir, &mut |_| {}).unwrap();
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
}

#[test]
fn a_symlink_is_removed_as_a_link_and_its_target_is_never_entered() {
    let temp = Temp::new("links");
    let outside = temp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("precious"), b"keep me").unwrap();
    let root = temp.path().join("tree");
    std::fs::create_dir_all(&root).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("to-dir")).unwrap();
    std::os::unix::fs::symlink(outside.join("precious"), root.join("to-file")).unwrap();
    std::os::unix::fs::symlink("nowhere", root.join("dangling")).unwrap();
    let dir = PlatformRootedDir::open(&root).unwrap();
    let removed = remove_contents(&dir, &mut |_| {}).unwrap();
    assert_eq!(removed.files, 3);
    assert_eq!(removed.bytes, 0, "a link weighs nothing");
    assert_eq!(std::fs::read(outside.join("precious")).unwrap(), b"keep me");
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
}

#[test]
fn read_only_directories_are_made_writable_and_removed() {
    let temp = Temp::new("readonly");
    let root = temp.path().join("tree");
    std::fs::create_dir_all(root.join("mod/inner")).unwrap();
    std::fs::write(root.join("mod/inner/file"), b"x").unwrap();
    std::fs::write(root.join("mod/file"), b"y").unwrap();
    std::fs::set_permissions(
        root.join("mod/inner"),
        std::fs::Permissions::from_mode(0o555),
    )
    .unwrap();
    std::fs::set_permissions(root.join("mod"), std::fs::Permissions::from_mode(0o555)).unwrap();
    let dir = PlatformRootedDir::open(&root).unwrap();
    let removed = remove_contents(&dir, &mut |_| {}).unwrap();
    assert_eq!(removed.files, 2);
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
}

#[test]
fn a_name_that_is_not_utf8_goes_only_where_nothing_is_rescued() {
    use std::os::unix::ffi::OsStrExt;
    let temp = Temp::new("nonutf8");
    let root = temp.path().join("tree");
    std::fs::create_dir_all(&root).unwrap();
    let odd = std::ffi::OsStr::from_bytes(b"bad-\xff-name");
    std::fs::write(root.join(odd), b"x").unwrap();
    let dir = PlatformRootedDir::open(&root).unwrap();
    // Project data is compared by its name, which a rescue cannot hold.
    let err = remove_known(&dir, &Known::default(), &mut |_| {}).unwrap_err();
    assert_eq!(err.code, "ws/delete-failed");
    assert!(root.join(odd).exists(), "it is still there, not skipped");
    // A folder of ckpt's own is emptied whole, whatever the names in it: a
    // commit can have such a one.
    std::fs::create_dir(root.join(std::ffi::OsStr::from_bytes(b"d\xe9"))).unwrap();
    let removed = remove_contents(&dir, &mut |_| {}).unwrap();
    assert_eq!((removed.files, removed.dirs), (1, 1));
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
}

#[test]
fn dt_unknown_refuses_store_and_bare_repo_that_appeared_in_ignored_dir() {
    use checkpoint_fs::dt_unknown_test::{force_unknown_entries, on_metadata};

    // 1. A Checkpoints store created inside an ignored dir after plan must be
    //    refused even when directory listings return DT_UNKNOWN.
    {
        let temp = Temp::new("dt-unknown-store");
        let root = temp.path().join("tree");
        let store = root.join("target/sneaky-store");
        for sub in ["heads", "records", "objects"] {
            std::fs::create_dir_all(store.join(sub)).unwrap();
        }
        std::fs::write(store.join("store.json"), b"{}").unwrap();
        std::fs::write(store.join("heads/main.json"), b"{}").unwrap();
        let full = Known {
            ignored: ["target".to_string()].into_iter().collect(),
            ..Known::default()
        };
        let dir = PlatformRootedDir::open(&root).unwrap();
        let _unknown = force_unknown_entries();
        let err = remove_known(&dir, &full.ignored_only(), &mut |_| {}).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify", "{}", err.message);
        assert!(store.join("store.json").exists());
        assert!(store.join("heads/main.json").exists());
    }

    // 2. A bare Git repository inside an ignored dir must also be refused under DT_UNKNOWN.
    {
        let temp = Temp::new("dt-unknown-bare");
        let root = temp.path().join("tree");
        let bare = root.join("target/sneaky-bare");
        for sub in ["objects", "refs"] {
            std::fs::create_dir_all(bare.join(sub)).unwrap();
        }
        std::fs::write(bare.join("HEAD"), b"ref: refs/heads/main\n").unwrap();
        let full = Known {
            ignored: ["target".to_string()].into_iter().collect(),
            ..Known::default()
        };
        let dir = PlatformRootedDir::open(&root).unwrap();
        let _unknown = force_unknown_entries();
        let err = remove_known(&dir, &full.ignored_only(), &mut |_| {}).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify", "{}", err.message);
        assert!(bare.join("HEAD").exists());
    }

    // 3. Metadata failure on a store sentinel under DT_UNKNOWN fails closed
    //    ("might be a store"), refusing rather than deleting.
    {
        let temp = Temp::new("dt-unknown-fail-closed");
        let root = temp.path().join("tree");
        let store = root.join("target/maybe-store");
        for sub in ["heads", "records", "objects"] {
            std::fs::create_dir_all(store.join(sub)).unwrap();
        }
        std::fs::write(store.join("store.json"), b"{}").unwrap();
        let full = Known {
            ignored: ["target".to_string()].into_iter().collect(),
            ..Known::default()
        };
        let dir = PlatformRootedDir::open(&root).unwrap();
        let _unknown = force_unknown_entries();
        let _meta = on_metadata(|rel| {
            if rel == "heads" {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected EACCES on store sentinel metadata",
                ));
            }
            Ok(())
        });
        let err = remove_known(&dir, &full.ignored_only(), &mut |_| {}).unwrap_err();
        assert_eq!(err.code, "ws/changed-after-verify", "{}", err.message);
        assert!(store.join("store.json").exists());
        assert!(store.join("heads").exists());
    }

    // 4. A decoy where `heads` is a regular file (not a directory) is resolved
    //    accurately under DT_UNKNOWN and deleted rather than falsely refused.
    {
        let temp = Temp::new("dt-unknown-decoy");
        let root = temp.path().join("tree");
        let decoy = root.join("target/not-a-store");
        for sub in ["records", "objects"] {
            std::fs::create_dir_all(decoy.join(sub)).unwrap();
        }
        std::fs::write(decoy.join("store.json"), b"{}").unwrap();
        std::fs::write(decoy.join("heads"), b"plain file, not a dir").unwrap();
        let full = Known {
            ignored: ["target".to_string()].into_iter().collect(),
            ..Known::default()
        };
        let dir = PlatformRootedDir::open(&root).unwrap();
        let _unknown = force_unknown_entries();
        remove_known(&dir, &full.ignored_only(), &mut |_| {}).unwrap();
        assert!(!root.join("target").exists(), "decoy ignored dir removed");
    }
}
