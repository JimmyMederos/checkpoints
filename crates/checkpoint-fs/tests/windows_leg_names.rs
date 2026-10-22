//! The Windows backend's own check of the names it is handed (docs/HAZARDS.md
//! W15; PR #3 review 3, item 4). `RootedDir` validates every path before it
//! reaches the backend, so none of this is reachable today; the backend must
//! not depend on that. Raw `WinDir`, real directories, real NT calls.
//!
//! - Relative to a held handle the kernel reads an EMPTY name as the directory
//!   itself: `remove_dir("")` deleted the held root and `rename("", ..)` moved
//!   it. `.` was accepted by `open_subdir` (the clone idiom).
//! - NTFS reads `name:stream` as an alternate data stream: `remove_file`
//!   of `foo::$DATA` deleted `foo`, `create_staging("foo:new")` made a stream.

#![cfg(windows)]

use std::ffi::OsStr;

use checkpoint_fs::backend::windows_impl::WinDir;
use checkpoint_fs::backend::DirHandle;

mod support;
use support::TempDir;

const BAD: [&str; 9] = [
    "",
    ".",
    "..",
    "foo:new",
    "foo::$DATA",
    "foo:stream:$DATA",
    ":",
    "a/b",
    "a\\b",
];

fn einval(err: &std::io::Error, what: &str) {
    assert_eq!(err.raw_os_error(), Some(123), "{what}: {err:?}");
    assert_eq!(checkpoint_format::os_code::os_code(err), "EINVAL", "{what}");
}

/// `remove_dir("")` used to mark the HELD ROOT for deletion. The root is empty
/// here, so nothing but the name check stops it.
#[test]
fn removing_the_empty_name_does_not_delete_the_held_directory() {
    let tmp = TempDir::new("win-name-remove-self");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    let dir = WinDir::open_root(&root_path).unwrap();
    for bad in [OsStr::new(""), OsStr::new(".")] {
        let err = dir.remove_dir(bad).unwrap_err();
        einval(&err, &format!("remove_dir({bad:?})"));
        let err = dir.remove_file(bad).unwrap_err();
        einval(&err, &format!("remove_file({bad:?})"));
    }
    assert!(root_path.is_dir(), "the held root must still exist");
}

/// `rename("", other, "moved")` used to move the held root into `other`.
#[test]
fn renaming_the_empty_name_does_not_move_the_held_directory() {
    let tmp = TempDir::new("win-name-rename-self");
    let root_path = tmp.path().join("root");
    let other_path = tmp.path().join("other");
    std::fs::create_dir_all(&root_path).unwrap();
    std::fs::create_dir_all(&other_path).unwrap();
    std::fs::write(root_path.join("keep"), "KEEP").unwrap();
    let dir = WinDir::open_root(&root_path).unwrap();
    let other = WinDir::open_root(&other_path).unwrap();
    for bad in [OsStr::new(""), OsStr::new(".")] {
        let err = dir.rename(bad, &other, OsStr::new("moved")).unwrap_err();
        einval(&err, &format!("rename({bad:?} -> moved)"));
        let err = dir
            .rename_noreplace(bad, &other, OsStr::new("moved"))
            .unwrap_err();
        einval(&err, &format!("rename_noreplace({bad:?} -> moved)"));
        let err = dir.rename(OsStr::new("keep"), &other, bad).unwrap_err();
        einval(&err, &format!("rename(keep -> {bad:?})"));
    }
    assert_eq!(
        std::fs::read_to_string(root_path.join("keep")).unwrap(),
        "KEEP"
    );
    assert!(std::fs::read_dir(&other_path).unwrap().next().is_none());
}

/// Every entry point that takes a name refuses every bad one, and changes
/// nothing: the file `foo`, its data stream and the directory stay as they were.
#[test]
fn every_entry_point_refuses_an_empty_dot_colon_or_separator_name() {
    let tmp = TempDir::new("win-name-all");
    let root_path = tmp.path().join("root");
    let other_path = tmp.path().join("other");
    std::fs::create_dir_all(&root_path).unwrap();
    std::fs::create_dir_all(&other_path).unwrap();
    std::fs::write(root_path.join("foo"), "FOO").unwrap();
    let dir = WinDir::open_root(&root_path).unwrap();
    let other = WinDir::open_root(&other_path).unwrap();

    for bad in BAD {
        let name = OsStr::new(bad);
        let what = |op: &str| format!("{op}({bad:?})");
        einval(
            &dir.open_subdir(name).err().expect("open_subdir"),
            &what("open_subdir"),
        );
        einval(
            &dir.open_subdir_no_xdev(name)
                .err()
                .expect("open_subdir_no_xdev"),
            &what("open_subdir_no_xdev"),
        );
        einval(&dir.open_file(name).unwrap_err(), &what("open_file"));
        einval(
            &dir.open_file_write(name).unwrap_err(),
            &what("open_file_write"),
        );
        einval(
            &dir.symlink_metadata(name).unwrap_err(),
            &what("symlink_metadata"),
        );
        einval(
            &dir.probe_replace(name).unwrap_err(),
            &what("probe_replace"),
        );
        einval(&dir.create_dir(name).unwrap_err(), &what("create_dir"));
        einval(
            &dir.create_staging(name).unwrap_err(),
            &what("create_staging"),
        );
        einval(&dir.remove_file(name).unwrap_err(), &what("remove_file"));
        einval(&dir.remove_dir(name).unwrap_err(), &what("remove_dir"));
        einval(&dir.chmod(name, 0o644).unwrap_err(), &what("chmod"));
        einval(
            &dir.create_symlink(OsStr::new("target"), name).unwrap_err(),
            &what("create_symlink"),
        );
        einval(
            &dir.rename(name, &other, OsStr::new("x")).unwrap_err(),
            &what("rename from"),
        );
        einval(
            &dir.rename(OsStr::new("foo"), &other, name).unwrap_err(),
            &what("rename to"),
        );
        einval(
            &dir.rename_noreplace(name, &other, OsStr::new("x"))
                .unwrap_err(),
            &what("rename_noreplace from"),
        );
        einval(
            &dir.rename_noreplace(OsStr::new("foo"), &other, name)
                .unwrap_err(),
            &what("rename_noreplace to"),
        );
    }

    assert_eq!(
        std::fs::read_to_string(root_path.join("foo")).unwrap(),
        "FOO"
    );
    let names: Vec<_> = std::fs::read_dir(&root_path)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from("foo")]);
    assert!(std::fs::read_dir(&other_path).unwrap().next().is_none());
    assert!(
        std::fs::File::open(root_path.join("foo:new")).is_err(),
        "no data stream may have been made"
    );
    assert!(root_path.is_dir());
}

/// `remove_file("foo::$DATA")` is `foo`: it used to delete it.
#[test]
fn the_default_data_stream_name_does_not_delete_the_file() {
    let tmp = TempDir::new("win-name-ads-remove");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    std::fs::write(root_path.join("foo"), "FOO").unwrap();
    let dir = WinDir::open_root(&root_path).unwrap();
    let err = dir.remove_file(OsStr::new("foo::$DATA")).unwrap_err();
    einval(&err, "remove_file(foo::$DATA)");
    assert_eq!(
        std::fs::read_to_string(root_path.join("foo")).unwrap(),
        "FOO"
    );
}

/// `create_staging("foo:new")` used to make a stream on `foo`.
#[test]
fn a_staging_name_with_a_colon_does_not_make_a_stream() {
    let tmp = TempDir::new("win-name-ads-stage");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    std::fs::write(root_path.join("foo"), "FOO").unwrap();
    let dir = WinDir::open_root(&root_path).unwrap();
    let err = dir.create_staging(OsStr::new("foo:new")).unwrap_err();
    einval(&err, "create_staging(foo:new)");
    assert!(std::fs::read_to_string(root_path.join("foo:new")).is_err());
    assert_eq!(
        std::fs::read_to_string(root_path.join("foo")).unwrap(),
        "FOO"
    );
}

/// What the backend does need still works: a clone of the held handle, the
/// listing (which opens the directory itself), and ordinary names.
#[test]
fn the_handle_clone_the_listing_and_ordinary_names_still_work() {
    let tmp = TempDir::new("win-name-ok");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(root_path.join("sub")).unwrap();
    std::fs::write(root_path.join("a.txt"), "A").unwrap();
    std::fs::write(root_path.join("sub").join("b.txt"), "B").unwrap();
    let dir = WinDir::open_root(&root_path).unwrap();

    let clone = dir.try_clone().unwrap();
    let mut listed: Vec<String> = clone
        .entries()
        .unwrap()
        .into_iter()
        .map(|e| e.name.to_string_lossy().into_owned())
        .collect();
    listed.sort();
    assert_eq!(listed, vec!["a.txt", "sub"]);
    assert_eq!(dir.entries_limited(10).unwrap().len(), 2);
    assert_eq!(
        dir.identity().unwrap(),
        clone.identity().unwrap(),
        "the clone is the same directory"
    );

    // open_path with no components is a clone; with components it walks.
    assert_eq!(dir.open_path(&[]).unwrap().entries().unwrap().len(), 2);
    let sub = dir.open_path(&["sub"]).unwrap();
    assert_eq!(sub.entries().unwrap().len(), 1);

    // Ordinary names, including one with a dot inside and non-ASCII.
    sub.create_dir(OsStr::new("d.e")).unwrap();
    let staged = sub
        .create_staging(OsStr::new("write-1-\u{e9}.tmp"))
        .unwrap();
    drop(staged);
    sub.rename(OsStr::new("write-1-\u{e9}.tmp"), &sub, OsStr::new("c.txt"))
        .unwrap();
    sub.remove_file(OsStr::new("c.txt")).unwrap();
    sub.remove_dir(OsStr::new("d.e")).unwrap();
}
