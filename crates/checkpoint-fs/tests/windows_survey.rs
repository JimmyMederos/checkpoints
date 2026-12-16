//! `RootedDir::survey_for_removal` against real NTFS entries: what a
//! workspace removal would refuse or lose, found over the whole tree and
//! without touching it.

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_fs::{TreeSurvey, WinRootedDir};

#[path = "support/holder.rs"]
mod holder;
mod support;
use holder::ForeignPoint;
use support::bindlink::bind_or_skip;
use support::TempDir;

#[test]
fn holder_child() {
    holder::child(|_| unreachable!());
}

/// Everything under `build` goes without a rescue.
fn survey(tree: &Path) -> TreeSurvey {
    WinRootedDir::open(tree)
        .unwrap()
        .survey_for_removal(&|rel| rel == "build", 4)
}

/// The paths and codes of the sample of what is refused.
fn refused(survey: &TreeSurvey) -> Vec<(&str, &str)> {
    let sample = survey.refused.sample.iter();
    sample.map(|(path, e)| (path.as_str(), e.code)).collect()
}

fn tree(tag: &str) -> (TempDir, PathBuf) {
    let tmp = TempDir::new(tag);
    let tree = tmp.path().join("tree");
    std::fs::create_dir_all(tree.join("src/deep")).unwrap();
    std::fs::create_dir_all(tree.join("build/out")).unwrap();
    for file in ["a.txt", "src/b.txt", "src/deep/c.txt", "build/out/d.o"] {
        std::fs::write(tree.join(file), "x").unwrap();
    }
    (tmp, tree)
}

fn verbatim(path: &Path) -> PathBuf {
    let path = std::fs::canonicalize(path.parent().unwrap())
        .unwrap()
        .join(path.file_name().unwrap());
    assert!(path.to_str().unwrap().starts_with(r"\\?\"));
    path
}

#[test]
fn an_ordinary_tree_is_counted_and_nothing_is_refused() {
    let (_tmp, tree) = tree("survey-plain");
    let found = survey(&tree);
    assert_eq!(found.entries, 8);
    assert_eq!(refused(&found), []);
    assert_eq!((found.unread.entries, found.streams.entries), (0, 0));
}

/// Every refusal, each in a folder of its own, with the removal's own code,
/// in the order of the paths.
#[test]
fn each_thing_a_removal_refuses_is_found() {
    let (tmp, tree) = tree("survey-refused");
    let exact = tree.join("build/exact");
    std::fs::create_dir(&exact).unwrap();
    let set = Command::new("fsutil")
        .args(["file", "setCaseSensitiveInfo"])
        .arg(&exact)
        .arg("enable")
        .output()
        .unwrap();
    assert!(set.status.success(), "{set:?}");
    let file_point = ForeignPoint::set(&tree.join("src/b.txt"));
    std::fs::create_dir(tree.join("src/tagged")).unwrap();
    let folder_point = ForeignPoint::set(&tree.join("src/tagged"));
    let outside = tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("keep.txt"), "kept").unwrap();
    let bound = tree.join("bound");
    std::fs::create_dir(&bound).unwrap();
    let Some(link) = bind_or_skip(&bound, &outside, false) else {
        return;
    };
    let found = survey(&tree);
    assert_eq!(
        refused(&found),
        [
            ("bound", "fs/mount-boundary"),
            ("build/exact", "fs/case-sensitive-directory"),
            ("src/b.txt", "fs/reparse-point-refused"),
            ("src/tagged", "fs/reparse-point-refused"),
        ],
        "{found:?}"
    );
    assert_eq!(found.refused.entries, 4);
    drop(link);
    drop((file_point, folder_point));
    assert_eq!(
        std::fs::read_to_string(outside.join("keep.txt")).unwrap(),
        "kept"
    );
}

/// A name only the kernel takes is deletable where nothing is saved, and
/// refused where a checkpoint would have to spell it.
#[test]
fn a_name_no_checkpoint_can_spell_is_refused_only_where_it_would_be_saved() {
    let (_tmp, tree) = tree("survey-names");
    std::fs::write(verbatim(&tree.join("build/out/trail.")), "x").unwrap();
    std::fs::write(verbatim(&tree.join("build/CON")), "x").unwrap();
    assert_eq!(refused(&survey(&tree)), []);
    std::fs::write(verbatim(&tree.join("src/trail.")), "x").unwrap();
    let found = survey(&tree);
    assert_eq!(found.refused.entries, 1, "{found:?}");
    assert_eq!(found.refused.sample[0].0, "src/trail.");
}

/// A link is one entry: nothing behind it is looked at or counted.
#[test]
fn nothing_behind_a_link_is_looked_at() {
    let (tmp, tree) = tree("survey-links");
    let outside = tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("note.txt:stream"), "x").unwrap();
    let made = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(tree.join("build").join("away"))
        .arg(&outside)
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    let found = survey(&tree);
    assert_eq!(found.entries, 9);
    assert_eq!(refused(&found), []);
    assert_eq!(found.streams.entries, 0);
    std::fs::remove_dir(tree.join("build").join("away")).unwrap();
}

/// What may not be listed is neither refused nor passed over.
#[test]
fn a_folder_that_cannot_be_listed_is_unread() {
    let (_tmp, tree) = tree("survey-unread");
    /// Taken back however the test ends, or the folder could not be removed.
    struct Denied(PathBuf);
    impl Denied {
        fn icacls(&self, args: &[&str]) -> std::process::Output {
            let mut icacls = Command::new("icacls");
            icacls.arg(&self.0).args(args).output().unwrap()
        }
    }
    impl Drop for Denied {
        fn drop(&mut self) {
            self.icacls(&["/remove:d", "*S-1-1-0"]);
        }
    }
    let denied = Denied(tree.join("build/out"));
    let out = denied.icacls(&["/deny", "*S-1-1-0:(RD)"]);
    assert!(out.status.success(), "{out:?}");
    let found = survey(&tree);
    drop(denied);
    assert_eq!(refused(&found), []);
    assert_eq!(found.unread.entries, 1, "{found:?}");
    assert_eq!(found.unread.sample[0].0, "build/out");
    assert_eq!(found.unread.sample[0].1.code, "EACCES");
}

/// The first five by path, whatever order the workers met them in, and how
/// many there are; a folder's streams and the tree's own count.
#[test]
fn streams_are_counted_with_the_first_few_by_path() {
    let (_tmp, tree) = tree("survey-streams");
    for n in (0..30).rev() {
        let file = tree.join(format!("src/deep/f{n:02}"));
        std::fs::write(&file, "x").unwrap();
        std::fs::write(format!("{}:one", file.display()), "x").unwrap();
        std::fs::write(format!("{}:two", file.display()), "x").unwrap();
        std::fs::write(format!("{}:Zone.Identifier", file.display()), "x").unwrap();
    }
    std::fs::write(
        format!("{}:Zone.Identifier", tree.join("a.txt").display()),
        "x",
    )
    .unwrap();
    std::fs::write(format!("{}:of-a-folder", tree.join("src").display()), "x").unwrap();
    std::fs::write(format!("{}:of-the-top", tree.display()), "x").unwrap();
    let found = survey(&tree);
    assert_eq!(found.streams.entries, 32);
    let paths: Vec<&str> = found
        .streams
        .sample
        .iter()
        .map(|(p, _)| p.as_str())
        .collect();
    assert_eq!(
        paths,
        [".", "src", "src/deep/f00", "src/deep/f01", "src/deep/f02"]
    );
    assert_eq!(found.streams.sample[0].1, ["of-the-top"]);
    assert_eq!(found.streams.sample[2].1, ["one", "two"]);
}

/// Before a folder is adopted: the same refusals over the whole tree, also in
/// what a removal would call disposable, with whose each entry is. A name that
/// no checkpoint can spell is for a save to refuse.
#[test]
fn an_adoption_asks_whose_each_entry_is() {
    let (_tmp, tree) = tree("survey-adoption");
    std::fs::create_dir_all(tree.join("build/out/.checkpoints")).unwrap();
    std::fs::write(verbatim(&tree).join("build").join("odd."), "x").unwrap();
    let theirs = |path: &str, folder: bool| folder && path.ends_with("/.checkpoints");
    let look = || {
        let root = WinRootedDir::open(&tree).unwrap();
        root.survey_for_adoption(&theirs, 4)
    };
    let found = look();
    assert_eq!(refused(&found.tree), []);
    assert_eq!(found.tree.unread.entries, 0);
    assert_eq!(found.foreign.entries, 0, "{:?}", found.foreign);
    assert_eq!(found.theirs.entries, 1);
    assert_eq!(found.theirs.sample[0].0, "build/out/.checkpoints");

    for path in [tree.join("build/out/d.o"), tree.clone()] {
        let set = Command::new("icacls")
            .arg(&path)
            .args(["/setowner", "*S-1-5-18"])
            .output()
            .unwrap();
        assert!(set.status.success(), "{set:?}");
    }
    let point = ForeignPoint::set(&tree.join("build/out/d.o"));
    let found = look();
    let system = |path: &str| (path.to_string(), "S-1-5-18".to_string());
    assert_eq!(found.foreign.sample, [system("."), system("build/out/d.o")]);
    assert_eq!(
        refused(&found.tree),
        [("build/out/d.o", "fs/reparse-point-refused")]
    );
    drop(point);
}

#[test]
fn a_bind_link_anywhere_on_the_way_is_found() {
    let (tmp, tree) = tree("survey-way");
    let way = |path: &Path| checkpoint_fs::windows_no_bind_link_on_the_way(path);
    way(&tree.join("src").join("deep")).unwrap();
    let at = tmp.path().join("bound");
    std::fs::create_dir(&at).unwrap();
    let Some(link) = bind_or_skip(&at, &tree, false) else {
        return;
    };
    for path in [at.clone(), at.join("src"), at.join("src").join("deep")] {
        assert_eq!(
            way(&path).unwrap_err().code,
            "fs/mount-boundary",
            "{path:?}"
        );
    }
    drop(link);
    way(&at).unwrap();
}
