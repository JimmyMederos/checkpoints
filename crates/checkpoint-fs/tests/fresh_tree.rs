//! [`FreshTree`]: a tree built in a directory this process just created.
//! Nothing that is already at a name is opened, truncated, written through
//! or followed; directories are held, not re-walked; a planted link
//! refuses; `discard` removes only what the build made.
#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use std::os::unix::fs::PermissionsExt;

use checkpoint_fs::StdRootedDir;
use support::TempDir;

fn names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn the_root_is_created_exclusively() {
    let base = TempDir::new("fresh-exclusive");
    let root = StdRootedDir::open(base.path()).unwrap();
    std::fs::create_dir(base.path().join("taken")).unwrap();
    std::os::unix::fs::symlink("/tmp", base.path().join("link")).unwrap();
    assert!(root.create_fresh_tree("taken").is_err());
    assert!(root.create_fresh_tree("link").is_err());
    assert!(root.create_fresh_tree("a/b").is_err());
    assert!(root.create_fresh_tree("new").is_ok());
}

#[test]
fn files_dirs_and_links_are_created_at_their_names_with_their_modes() {
    let base = TempDir::new("fresh-basic");
    let root = StdRootedDir::open(base.path()).unwrap();
    let mut tree = root.create_fresh_tree("t").unwrap();
    tree.create_dir("a").unwrap();
    tree.create_dir("a/b").unwrap();
    // Idempotent for a directory this tree made.
    tree.create_dir("a").unwrap();
    assert_eq!(tree.directory_count(), 2);
    tree.write_file("a/b/x", b"xx", Some(0o751), false).unwrap();
    tree.write_file("y", b"", None, true).unwrap();
    tree.write_file("g", b"g", Some(0o4775), false).unwrap();
    tree.create_symlink("a/l", "../../../escapes").unwrap();
    let t = base.path().join("t");
    assert_eq!(std::fs::read(t.join("a/b/x")).unwrap(), b"xx");
    let mode = |p: &str| {
        std::fs::symlink_metadata(t.join(p))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777
    };
    assert_eq!(mode("a/b/x"), 0o751);
    assert_eq!(
        mode("g"),
        0o4775,
        "group write is set past the umask, setuid after the bytes (a write strips it)"
    );
    assert_eq!(
        std::fs::read_link(t.join("a/l")).unwrap().to_string_lossy(),
        "../../../escapes"
    );
    // A parent this tree did not create is refused, not walked to.
    assert!(tree.write_file("zz/x", b"x", None, false).is_err());
    std::fs::create_dir(t.join("outside-made")).unwrap();
    assert!(tree
        .write_file("outside-made/x", b"x", None, false)
        .is_err());
    // One barrier for the filesystem where the platform has one (Linux's
    // syncfs); macOS answers `false` and relies on the directory syncs.
    assert_eq!(
        tree.sync_filesystem().unwrap(),
        checkpoint_fs::FILESYSTEM_SYNC_AVAILABLE
    );
    assert!(tree.sync_directories().unwrap());
}

#[test]
fn an_existing_entry_is_never_opened_truncated_or_followed() {
    let base = TempDir::new("fresh-hostile");
    let root = StdRootedDir::open(base.path()).unwrap();
    let mut tree = root.create_fresh_tree("t").unwrap();
    tree.create_dir("d").unwrap();
    let t = base.path().join("t");
    let victim = base.path().join("victim");
    std::fs::write(&victim, b"precious").unwrap();
    // Planted where a file is about to be created: a link and a file.
    std::os::unix::fs::symlink(&victim, t.join("d/link")).unwrap();
    std::fs::write(t.join("d/file"), b"theirs").unwrap();
    assert!(tree
        .write_file("d/link", b"evil", Some(0o644), false)
        .is_err());
    assert!(tree.write_file("d/file", b"evil", None, false).is_err());
    assert!(tree.create_symlink("d/file", "x").is_err());
    assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
    assert_eq!(std::fs::read(t.join("d/file")).unwrap(), b"theirs");
    // Planted where a directory is about to be created: a link to a
    // directory outside. Creation fails at mkdirat; nothing goes through it.
    std::fs::create_dir(base.path().join("outside")).unwrap();
    std::os::unix::fs::symlink(base.path().join("outside"), t.join("sub")).unwrap();
    assert!(tree.create_dir("sub").is_err());
    assert!(tree.write_file("sub/x", b"x", None, false).is_err());
    assert!(names(&base.path().join("outside")).is_empty());
}

#[test]
fn a_directory_moved_away_or_replaced_is_never_written_through() {
    let base = TempDir::new("fresh-moved");
    let root = StdRootedDir::open(base.path()).unwrap();
    let mut tree = root.create_fresh_tree("t").unwrap();
    tree.create_dirs(["d", "e"]).unwrap();
    let t = base.path().join("t");
    // `d` moved out and a link to somewhere else put at its name: the
    // reopen does not follow it.
    std::fs::rename(t.join("d"), base.path().join("moved")).unwrap();
    std::fs::create_dir(base.path().join("elsewhere")).unwrap();
    std::os::unix::fs::symlink(base.path().join("elsewhere"), t.join("d")).unwrap();
    assert!(tree.write_file("d/x", b"x", None, false).is_err());
    // `e` replaced by another real directory: refused by identity.
    std::fs::rename(t.join("e"), base.path().join("moved-e")).unwrap();
    std::fs::create_dir(t.join("e")).unwrap();
    let err = tree.write_file("e/x", b"x", None, false).unwrap_err();
    assert_eq!(err.code, "fs/fresh-tree-changed");
    assert!(names(&base.path().join("elsewhere")).is_empty());
    assert!(names(&base.path().join("moved")).is_empty());
    assert!(names(&t.join("e")).is_empty());
}

#[test]
fn a_wide_tree_needs_no_descriptor_per_directory() {
    // Creation holds only the handles on the current path; writing holds
    // one per open directory. 3,000 sibling directories, created in one
    // call and written one at a time, with every handle dropped in between.
    let base = TempDir::new("fresh-wide");
    let root = StdRootedDir::open(base.path()).unwrap();
    let mut tree = root.create_fresh_tree("t").unwrap();
    let dirs: Vec<String> = (0..3000).map(|i| format!("w/d{i:04}/x")).collect();
    let mut all: Vec<String> = vec!["w".into()];
    for d in &dirs {
        all.push(d.rsplit_once('/').unwrap().0.to_string());
        all.push(d.clone());
    }
    tree.create_dirs(all.iter().map(String::as_str)).unwrap();
    assert_eq!(tree.directory_count(), 6001);
    // This process's open descriptors: /proc/self/fd on Linux, /dev/fd on
    // macOS.
    let fd_dir = if cfg!(target_os = "macos") {
        "/dev/fd"
    } else {
        "/proc/self/fd"
    };
    let fds = || std::fs::read_dir(fd_dir).unwrap().count();
    let before = fds();
    for d in &dirs {
        let dir = tree.open_dir(d).unwrap();
        dir.write_file(&format!("{d}/f"), b"f", Some(0o644), false)
            .unwrap();
    }
    // (A margin for the other tests of this binary running beside it.)
    assert!(fds() < before + 64, "no descriptor is kept per directory");
}

#[test]
fn discard_removes_what_the_build_made_and_nothing_else() {
    let base = TempDir::new("fresh-discard");
    let root = StdRootedDir::open(base.path()).unwrap();
    let mut tree = root.create_fresh_tree("t").unwrap();
    for d in ["a", "a/b", "a/b/c", "e"] {
        tree.create_dir(d).unwrap();
    }
    tree.write_file("a/b/c/f", b"f", None, false).unwrap();
    tree.create_symlink("e/l", "f").unwrap();
    tree.discard(["a/b/c/f", "e/l", "never/written"]).unwrap();
    assert!(names(&base.path().join("t")).is_empty());

    let mut tree = root.create_fresh_tree("s").unwrap();
    tree.create_dir("a").unwrap();
    std::fs::write(base.path().join("s/a/stranger"), b"not ours").unwrap();
    assert!(
        tree.discard(Vec::<&str>::new()).is_err(),
        "rmdir refuses a stranger"
    );
    assert_eq!(
        std::fs::read(base.path().join("s/a/stranger")).unwrap(),
        b"not ours"
    );
}

#[test]
fn a_private_dir_is_unique_and_mode_0700() {
    let base = TempDir::new("fresh-private");
    let root = StdRootedDir::open(base.path()).unwrap();
    let (a, _) = root.create_private_dir(".stage-").unwrap();
    let (b, _) = root.create_private_dir(".stage-").unwrap();
    assert_ne!(a, b);
    assert!(
        a.starts_with(".stage-") && !a.starts_with(".stage--"),
        "{a}"
    );
    let mode = std::fs::metadata(base.path().join(&a))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
}
