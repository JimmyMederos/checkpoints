//! What a recycle asks of a tree on Windows (docs/HAZARDS.md W58, H154):
//! `RootedDir::child_open_check` against real programs that hold it, and
//! `newest_write` and `unsaved_streams` against real entries.

#![cfg(windows)]

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use checkpoint_fs::{HandleIdentity, HolderOptions, OpenCheck, RemovalCheck, WinRootedDir};

#[path = "support/holder.rs"]
mod holder;
mod support;
use holder::{Break, Hold, Holder, Lease, GENERIC_READ, READ_WRITE};
use support::TempDir;

#[test]
fn holder_child() {
    holder::child(|_| unreachable!());
}

const ALL: u32 = 7;
/// Longer than a virus scanner keeps a new file.
const PATIENT: Duration = Duration::from_secs(60);
/// A holder of the test stays: no need to wait for it.
const AT_ONCE: Duration = Duration::from_millis(50);

/// `Tree`, with a file at the top and one deep down, each with a stream.
struct Tree {
    tmp: TempDir,
    root: PathBuf,
}

impl Tree {
    fn new(tag: &str) -> Tree {
        let tmp = TempDir::new(tag);
        let root = tmp.path().join("Tree");
        std::fs::create_dir_all(root.join("sub").join("deep")).unwrap();
        std::fs::write(root.join("a.txt"), vec![b'x'; 5000]).unwrap();
        std::fs::write(root.join("sub\\deep\\file.txt"), vec![b'x'; 5000]).unwrap();
        for of in ["sub\\deep\\file.txt", "sub"] {
            std::fs::write(root.join(format!("{of}:side")), b"stream").unwrap();
        }
        Tree { tmp, root }
    }

    fn at(&self, rel: &str) -> PathBuf {
        match rel {
            "" => self.root.clone(),
            rel => self.root.join(rel.replace('/', "\\")),
        }
    }

    fn above(&self) -> WinRootedDir {
        WinRootedDir::open(self.tmp.path()).unwrap()
    }

    fn identity(&self) -> HandleIdentity {
        WinRootedDir::open(&self.root).unwrap().identity()
    }

    fn ask_as(&self, name: &str, retry: Duration) -> OpenCheck {
        let above = self.above();
        above
            .child_open_check(name, self.identity(), retry)
            .unwrap()
    }

    fn assert_free(&self) {
        let answer = self.ask_as("Tree", PATIENT);
        assert!(matches!(answer, OpenCheck::NothingOpen), "{answer:?}");
    }
}

#[test]
fn whatever_is_open_beneath_the_tree_is_noticed() {
    let tree = Tree::new("open-beneath");
    tree.assert_free();
    let open = |access, share| Hold::Open(access, share);
    for (hold, on) in [
        (Hold::Cwd, "sub"),
        (Hold::Cwd, "sub/deep"),
        (Hold::Watch, "sub"),
        (open(GENERIC_READ, ALL), "a.txt"),
        (open(GENERIC_READ, 1), "a.txt"),
        (open(READ_WRITE, ALL), "sub/deep/file.txt"),
        (open(READ_WRITE, 0), "sub/deep/file.txt"),
        // Its attributes alone.
        (open(0x80, ALL), "sub/deep/file.txt"),
        (open(GENERIC_READ, ALL), "sub/deep/file.txt:side"),
        (open(READ_WRITE, ALL), "sub:side"),
        (open(GENERIC_READ, ALL), "sub/deep"),
    ] {
        let holder = Holder::new(hold, &tree.at(on));
        let answer = tree.ask_as("Tree", AT_ONCE);
        assert!(
            matches!(answer, OpenCheck::Beneath),
            "{hold:?} {on}: {answer:?}"
        );
        holder.release();
        tree.assert_free();
    }
}

/// Windows lets the rename through for a handle on the folder itself that
/// shares everything. Those are asked for, with who has them.
#[test]
fn who_has_the_top_open_is_named() {
    let tree = Tree::new("open-top");
    let side = PathBuf::from(format!("{}:side", tree.root.display()));
    std::fs::write(&side, b"stream").unwrap();
    for (hold, on) in [
        (Hold::Cwd, ""),
        (Hold::Watch, ""),
        (Hold::Open(GENERIC_READ, ALL), ""),
        (Hold::Open(0x80, ALL), ""),
        (Hold::Open(0x80, 0), ""),
        (Hold::Open(GENERIC_READ, ALL), ":side"),
        (Hold::Open(READ_WRITE, ALL), ":side"),
    ] {
        let on = if on.is_empty() { &tree.root } else { &side };
        let holder = Holder::new(hold, on);
        match tree.ask_as("Tree", AT_ONCE) {
            OpenCheck::Top(by) => {
                assert!(
                    by.iter().any(|row| row.pid == holder.pid),
                    "{hold:?}: {by:?}"
                )
            }
            other => panic!("{hold:?} {}: {other:?}", on.display()),
        }
        holder.release();
        tree.assert_free();
    }
}

/// An elevated ckpt and a program without those rights.
#[test]
fn a_standard_users_program_is_noticed() {
    let tree = Tree::new("open-standard");
    let holder = Holder::as_standard_user(Hold::Cwd, &tree.at("sub"));
    let answer = tree.ask_as("Tree", AT_ONCE);
    assert!(matches!(answer, OpenCheck::Beneath), "{answer:?}");
    holder.release();
}

/// Somebody has the top open and lets go before anyone can say who it was (here
/// it is this process, which is never named): that is waited for, too.
#[test]
fn a_top_that_nobody_is_seen_to_have_open_is_asked_again() {
    use std::os::windows::fs::OpenOptionsExt;
    let tree = Tree::new("open-unnamed");
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .custom_flags(BACKUP_SEMANTICS)
        .open(&tree.root)
        .unwrap();
    let answer = tree.ask_as("Tree", AT_ONCE);
    assert!(matches!(answer, OpenCheck::CannotTell(_)), "{answer:?}");
    let letting_go = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(held);
    });
    tree.assert_free();
    letting_go.join().unwrap();
}

/// What this look does not see. Those that could write the file are found by the
/// look for what stops a removal. By nothing that is quick: the two that can only
/// read, and one that can write only a named stream, which a recycle meets on
/// build output alone (W58). Should Windows begin to refuse one, this says so.
#[test]
fn a_program_without_a_handle_is_not_noticed() {
    let tree = Tree::new("open-unseen");
    let library = tree.at("sub/held.dll");
    let system = std::env::var_os("SystemRoot").unwrap();
    std::fs::copy(Path::new(&system).join("System32\\version.dll"), &library).unwrap();
    let outside = tree.tmp.path().join("outside.txt");
    std::fs::hard_link(tree.at("a.txt"), &outside).unwrap();
    let mut stream = tree.at("sub/deep/file.txt").into_os_string();
    stream.push(":side");
    for (hold, on, is_seen) in [
        (Hold::View { writable: true }, tree.at("a.txt"), true),
        (Hold::View { writable: true }, PathBuf::from(stream), false),
        (Hold::Load, library.clone(), true),
        (Hold::Open(READ_WRITE, ALL), outside.clone(), true),
        (Hold::View { writable: false }, tree.at("a.txt"), false),
        (Hold::Open(GENERIC_READ, ALL), outside.clone(), false),
    ] {
        let holder = Holder::new(hold, &on);
        tree.assert_free();
        let removal = WinRootedDir::open(&tree.root)
            .unwrap()
            .removal_blockers(HolderOptions {
                retry: AT_ONCE,
                ..HolderOptions::default()
            });
        match removal {
            RemovalCheck::Blocked { by, .. } => {
                assert!(is_seen, "{hold:?}: {by:?}");
                assert!(by.iter().any(|row| row.pid == holder.pid), "{by:?}");
            }
            RemovalCheck::NoBlockerSeen => assert!(!is_seen, "{hold:?} was not seen"),
            other => panic!("{hold:?}: {other:?}"),
        }
        holder.release();
    }
}

/// The look is a rename. It must change nothing at all, by whatever name the
/// folder was asked for: not its name, its short name, a time or the USN.
#[test]
fn the_look_changes_nothing() {
    let tree = Tree::new("open-unchanged");
    let above = tree.above();
    let entries = ["Tree", "Tree/sub", "Tree/a.txt", ""];
    let facts = || {
        entries.map(|rel| {
            let mut facts = above.ntfs_facts(rel).unwrap().unwrap();
            // Where the next change on the volume goes.
            facts.journal.as_mut().unwrap().next_usn = 0;
            facts
        })
    };
    let listed = |flag: &str| {
        let out = std::process::Command::new("cmd")
            .args(["/C", "dir", flag])
            .arg(tree.tmp.path())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let line = text.lines().find(|line| line.contains("Tree"));
        line.unwrap_or_else(|| panic!("{text}")).to_string()
    };
    let before = (facts(), listed("/X"));
    for name in ["Tree", "tree", "TREE"] {
        let answer = tree.ask_as(name, PATIENT);
        assert!(matches!(answer, OpenCheck::NothingOpen), "{answer:?}");
        assert_eq!((facts(), listed("/X")), before, "asked as {name}");
    }
    // Refused, it changes nothing either.
    let holder = Holder::new(Hold::Cwd, &tree.at("sub"));
    let _ = tree.ask_as("tree", AT_ONCE);
    holder.release();
    assert_eq!((facts(), listed("/X")), before);
}

#[test]
fn a_handle_that_is_gone_in_a_moment_is_waited_for() {
    let tree = Tree::new("open-brief");
    let holder = Holder::new(Hold::Open(GENERIC_READ, ALL), &tree.at("a.txt"));
    let letting_go = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        holder.release();
    });
    tree.assert_free();
    letting_go.join().unwrap();
}

/// The rename waits for a program that has a lease, such as a file server. Not
/// for ever, and then it is not known. Nothing of ours stays open in the tree.
#[test]
fn a_program_that_never_answers_is_not_waited_for() {
    let tree = Tree::new("open-lease");
    let lease = Hold::Lease(Lease::ReadHandle, Break::Ignored);
    let holder = Holder::new(lease, &tree.at("sub/deep/file.txt"));
    let started = Instant::now();
    let answer = tree.ask_as("Tree", AT_ONCE);
    assert!(
        matches!(answer, OpenCheck::CannotTell(_) | OpenCheck::Beneath),
        "{answer:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(20));
    holder.release();
    tree.assert_free();
    let lease = Hold::Lease(Lease::ReadHandle, Break::Closes(100));
    let holder = Holder::new(lease, &tree.at("sub/deep/file.txt"));
    tree.assert_free();
    holder.release();
    std::fs::rename(&tree.root, tree.tmp.path().join("moved")).unwrap();
}

#[test]
fn another_folder_under_the_name_is_not_taken_for_the_tree() {
    let tree = Tree::new("open-other");
    let expected = tree.identity();
    let moved = tree.tmp.path().join("moved");
    std::fs::rename(&tree.root, &moved).unwrap();
    let ask = || {
        let above = tree.above();
        above.child_open_check("Tree", expected, AT_ONCE).unwrap()
    };
    let answer = ask();
    assert!(matches!(answer, OpenCheck::CannotTell(_)), "{answer:?}");
    std::fs::create_dir(&tree.root).unwrap();
    let answer = ask();
    assert!(matches!(answer, OpenCheck::CannotTell(_)), "{answer:?}");
    assert!(moved.join("a.txt").exists() && tree.root.exists());
}

fn written(path: &Path, at: SystemTime) {
    use std::os::windows::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    // FILE_FLAG_BACKUP_SEMANTICS: folders too.
    let file = options.write(true).custom_flags(0x0200_0000).open(path);
    file.unwrap().set_modified(at).unwrap();
}

/// The newest thing in the folders that are asked about, and only there: not
/// in the rest of the tree and not behind a junction.
#[test]
fn the_newest_write_is_found_in_the_folders_that_are_asked() {
    let tmp = TempDir::new("newest");
    let tree = tmp.path().join("tree");
    let at = |seconds: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + seconds);
    for folder in ["src", "a/target/deep", "b/target", "elsewhere"] {
        std::fs::create_dir_all(tree.join(folder)).unwrap();
    }
    let files = [
        ("src/new.rs", 900),
        ("a/target/one.o", 10),
        ("a/target/deep/two.o", 30),
        ("b/target/three.o", 20),
        ("elsewhere/four.o", 800),
    ];
    for (file, seconds) in files {
        std::fs::write(tree.join(file), "x").unwrap();
        written(&tree.join(file), at(seconds));
    }
    let link = tree.join("b/target/link");
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link.components().collect::<PathBuf>())
        .arg(tree.join("elsewhere").components().collect::<PathBuf>())
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    for folder in ["a/target/deep", "a/target", "b/target"] {
        written(&tree.join(folder), at(1));
    }
    let root = WinRootedDir::open(&tree).unwrap();
    let newest = |roots: &[&str]| {
        let roots: Vec<String> = roots.iter().map(|root| root.to_string()).collect();
        let found = root.newest_write(&roots, 4);
        assert_eq!(found.unread.entries, 0, "{found:?}");
        found.newest
    };
    let deep = Some((at(30), "a/target/deep/two.o".to_string()));
    assert_eq!(newest(&["a/target", "b/target"]), deep);
    let three = Some((at(20), "b/target/three.o".to_string()));
    assert_eq!(newest(&["b/target"]), three);
    assert_eq!(newest(&["c/target", "d"]), None);
    // A folder's own time counts: something was made or removed in it.
    written(&tree.join("a/target"), at(40));
    assert_eq!(newest(&["a/target"]).unwrap().1, "a/target");
    std::fs::remove_dir(link).unwrap();
}

/// A program can write a file through one name of a hard link, and the listing
/// of the folder that has the other name does not show its new time.
#[test]
fn a_write_through_another_hard_link_is_seen() {
    use std::io::Write;
    let tmp = TempDir::new("newest-link");
    let tree = tmp.path().join("tree");
    std::fs::create_dir_all(tree.join("target/deps")).unwrap();
    std::fs::write(tree.join("target/deps/app-1"), "x").unwrap();
    std::fs::hard_link(tree.join("target/deps/app-1"), tree.join("target/app")).unwrap();
    let old = SystemTime::now() - Duration::from_secs(3600);
    for path in ["target/app", "target/deps", "target"] {
        written(&tree.join(path), old);
    }
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(tree.join("target/deps/app-1"))
        .unwrap();
    file.write_all(b"more").unwrap();
    drop(file);
    let root = WinRootedDir::open(&tree).unwrap();
    let found = root.newest_write(&["target".to_string()], 4);
    assert!(
        found.newest.as_ref().unwrap().0 > old + Duration::from_secs(60),
        "{found:?}"
    );
}

#[test]
fn the_streams_no_checkpoint_holds_are_named() {
    let tree = Tree::new("streams");
    std::fs::write(tree.at("a.txt:Zone.Identifier"), "[ZoneTransfer]").unwrap();
    let root = WinRootedDir::open(&tree.root).unwrap();
    let streams = |rel: &str| root.unsaved_streams(rel).unwrap();
    assert_eq!(streams("a.txt"), Some(Vec::new()));
    assert_eq!(streams("gone"), None);
    for entry in ["sub", "sub/deep/file.txt"] {
        let found = streams(entry).unwrap();
        assert!(
            found.len() == 1 && OsStr::new(&found[0]).to_string_lossy().contains("side"),
            "{found:?}"
        );
    }
}
