//! `rename_dir_over_empty_into`: a directory takes the place of nothing, or of
//! an empty directory, and of nothing else (docs/HAZARDS.md H194).
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use checkpoint_fs::PlatformRootedDir;

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir =
            std::env::temp_dir().join(format!("ckpt-over-empty-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("from/tree/deep")).unwrap();
        fs::write(dir.join("from/tree/deep/a.txt"), "a\n").unwrap();
        fs::create_dir(dir.join("to")).unwrap();
        Scratch(fs::canonicalize(dir).unwrap())
    }

    fn rename(&self) -> Result<(), String> {
        let from = PlatformRootedDir::open(&self.0.join("from")).unwrap();
        let to = PlatformRootedDir::open(&self.0.join("to")).unwrap();
        from.rename_dir_over_empty_into("tree", &to, "here")
            .map_err(|err| err.code.to_string())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

#[test]
fn nothing_and_an_empty_directory_are_replaced() {
    for there in [false, true] {
        let s = Scratch::new(if there { "empty" } else { "absent" });
        let here = s.0.join("to/here");
        if there {
            fs::create_dir(&here).unwrap();
        }
        let tree = fs::metadata(s.0.join("from/tree")).unwrap().ino();
        s.rename().unwrap();
        assert_eq!(fs::metadata(&here).unwrap().ino(), tree);
        assert_eq!(fs::read(here.join("deep/a.txt")).unwrap(), b"a\n");
        assert!(!s.0.join("from/tree").exists());
    }
}

#[test]
fn anything_else_stays() {
    for what in ["full", "holds a directory", "file", "link", "link to empty"] {
        let s = Scratch::new(&what.replace(' ', "-"));
        let here = s.0.join("to/here");
        match what {
            "full" => {
                fs::create_dir(&here).unwrap();
                fs::write(here.join("mine.txt"), "mine\n").unwrap();
            }
            "holds a directory" => fs::create_dir_all(here.join("mine")).unwrap(),
            "file" => fs::write(&here, "mine\n").unwrap(),
            "link" => std::os::unix::fs::symlink("nowhere", &here).unwrap(),
            _ => {
                fs::create_dir(s.0.join("empty")).unwrap();
                std::os::unix::fs::symlink(s.0.join("empty"), &here).unwrap();
            }
        }
        let before = fs::symlink_metadata(&here).unwrap().ino();
        s.rename().expect_err(what);
        assert_eq!(fs::symlink_metadata(&here).unwrap().ino(), before, "{what}");
        assert!(s.0.join("from/tree/deep/a.txt").exists(), "{what}");
    }
}

/// `rename(2)` of a file replaces a file: only a directory is taken.
#[test]
fn what_is_renamed_is_a_directory() {
    let s = Scratch::new("source");
    let tree = s.0.join("from/tree");
    fs::remove_dir_all(&tree).unwrap();
    fs::write(&tree, "not a tree\n").unwrap();
    fs::write(s.0.join("to/here"), "mine\n").unwrap();
    s.rename().expect_err("a file");
    assert_eq!(fs::read(s.0.join("to/here")).unwrap(), b"mine\n");
}
