//! What somebody put or changed in the folders a stopped run left: it is never
//! removed, and what only a kill or a power loss did to a file is mended.

use super::*;

type Change = (&'static str, fn(&Stopped), &'static str);
type Damage = (&'static str, fn(&Stopped));

/// What somebody does, and the name it is told by.
const CHANGES: &[Change] = &[
    (
        "a new file",
        |s| write(&s.tree(), "mine/notes.txt", "my notes\n"),
        "mine/notes.txt",
    ),
    (
        "a new file that the project ignores",
        |s| {
            let exclude = s.w.proj().join(".git/info/exclude");
            let mut text = std::fs::read_to_string(&exclude).unwrap();
            text.push_str("*.secret\n");
            std::fs::write(exclude, text).unwrap();
            write(&s.tree(), "my.secret", "token\n");
        },
        "my.secret",
    ),
    (
        "more at the end of a file",
        |s| {
            let at = s.tree().join("README.md");
            let mut text = std::fs::read(&at).unwrap();
            text.extend_from_slice(b"and my line\n");
            std::fs::write(at, text).unwrap();
        },
        "README.md",
    ),
    (
        "another content of the same length",
        |s| {
            let at = s.tree().join("data/blob.bin");
            let mut bytes = std::fs::read(&at).unwrap();
            let last = bytes.len() - 1;
            bytes[last] = b'!';
            std::fs::write(at, bytes).unwrap();
        },
        "data/blob.bin",
    ),
    (
        "a file beside the tree",
        |s| write(&s.container, "mine.txt", "beside\n"),
        "mine.txt",
    ),
    (
        "a file that is called as ckpt's own are",
        |s| write(&s.tree(), "write-1f-00.tmp", "not a marker\n"),
        "write-1f-00.tmp",
    ),
    (
        "a file that was cut by hand",
        |s| {
            let at = s.tree().join("data/blob.bin");
            let bytes = std::fs::read(&at).unwrap();
            std::fs::write(at, &bytes[..bytes.len() / 2]).unwrap();
        },
        "data/blob.bin",
    ),
    (
        "zeros, more than the file had",
        |s| {
            let at = s.tree().join("data/blob.bin");
            let long = std::fs::read(&at).unwrap().len() + 1;
            std::fs::write(at, vec![0; long]).unwrap();
        },
        "data/blob.bin",
    ),
    (
        "an empty file that is called exactly as ckpt's own are",
        |s| write(&s.tree(), "write-1f-0123456789abcdef.tmp", ""),
        "write-1f-0123456789abcdef.tmp",
    ),
    (
        "an empty folder",
        |s| std::fs::create_dir_all(s.tree().join("mine/empty")).unwrap(),
        "mine",
    ),
    #[cfg(windows)]
    (
        "a named stream of the folder itself",
        |s| {
            let mut at = s.container.clone().into_os_string();
            at.push(":mine");
            std::fs::write(at, "hidden\n").unwrap();
        },
        "mine",
    ),
    #[cfg(windows)]
    (
        "a named stream",
        |s| std::fs::write(s.tree().join("two.txt:mine"), "hidden\n").unwrap(),
        "two.txt",
    ),
    (
        "a file in a folder's place",
        |s| {
            let folder = s.tree().join("src/deep");
            std::fs::remove_dir_all(&folder).unwrap();
            std::fs::write(folder, "a file now\n").unwrap();
        },
        "src/deep",
    ),
    (
        "a repository without a commit",
        |s| {
            let mine = s.tree().join("src/mine");
            s.w.git(&s.w.base, &["init", "-q", mine.to_str().unwrap()]);
        },
        "src/mine/.git",
    ),
    (
        "a link in a folder's place",
        |s| {
            let folder = s.tree().join("src/deep");
            let elsewhere = s.w.base.join("elsewhere");
            std::fs::rename(&folder, &elsewhere).unwrap();
            ws_sandbox::link_dir(&elsewhere, &folder);
        },
        "src/deep",
    ),
    (
        "a link to a folder elsewhere",
        |s| {
            let elsewhere = s.w.base.join("elsewhere");
            write(&elsewhere, "far.txt", "far away\n");
            ws_sandbox::link_dir(&elsewhere, &s.tree().join("link"));
        },
        "link",
    ),
];

/// The content of the container, whatever it is.
fn whole(s: &Stopped) -> Vec<(String, support::Entry)> {
    let mut all = snapshot(&s.container);
    let mut folder = s.container.clone().into_os_string();
    folder.push(":mine");
    for at in [s.tree().join("two.txt:mine"), folder.into()] {
        if let Ok(stream) = std::fs::read(at) {
            all.push(("stream".to_string(), support::Entry::File(0, stream)));
        }
    }
    all
}

/// Before the branch is there the tree would be built again: the run refuses,
/// and letting go of it leaves the folder whole.
#[test]
fn what_is_not_ckpts_is_not_built_over_and_not_removed() {
    for (what, change, name) in CHANGES {
        let s = Stopped::at("work-kept", "staged-private", &[]);
        change(&s);
        let before = whole(&s);
        let all = s.refuses("ws/new-staging-changed");
        assert!(all.contains(name), "{what}: {all}");
        assert!(all.contains(s.container.to_str().unwrap()), "{what}: {all}");
        assert_eq!(whole(&s), before, "{what}");
        assert!(!s.target.exists(), "{what}");
        let all = s.lets_go();
        assert!(all.contains(name), "{what}: {all}");
        assert!(all.contains(s.container.to_str().unwrap()), "{what}: {all}");
        assert!(!all.contains("Remove-Item"), "{what}: {all}");
        assert!(!all.contains("::Delete("), "{what}: {all}");
        let mut left = before;
        left.retain(|(path, _)| path != &format!("tree/{MARKER}"));
        assert_eq!(whole(&s), left, "{what}");
        assert!(!s.has_branch() && !s.private.exists(), "{what}");
        // A later run beside it says what it is, and offers no command either.
        let out = s.w.ckpt(&["ws", "new", "agent"]);
        assert_eq!(out.code, 0, "{what}: {}", said(&out));
        assert!(!said(&out).contains("Remove-Item"), "{}", said(&out));
        assert_eq!(whole(&s), left, "{what}");
        unlink(&s.tree().join("link"));
        unlink(&s.tree().join("src/deep"));
    }
}

/// The same once the machine was restarted: a file can then be cut short, and
/// the tree is built again, but nothing that only looks like that is ckpt's.
#[test]
fn what_no_power_loss_does_is_somebodys() {
    let changes: &[Change] = &[
        (
            "zeros, more than the file had",
            |s| {
                let at = s.tree().join("data/blob.bin");
                let long = std::fs::read(&at).unwrap().len() + 1;
                std::fs::write(at, vec![0; long]).unwrap();
            },
            "data/blob.bin",
        ),
        (
            "a carriage return in a binary file",
            |s| {
                let at = s.tree().join("data/blob.bin");
                let mut bytes = std::fs::read(&at).unwrap();
                bytes.insert(3, b'\r');
                std::fs::write(at, bytes).unwrap();
            },
            "data/blob.bin",
        ),
        (
            "an empty file that is called nearly as ckpt's own are",
            |s| write(&s.tree(), "write-notes.tmp", ""),
            "write-notes.tmp",
        ),
        (
            "an empty folder",
            |s| std::fs::create_dir(s.tree().join("src/empty")).unwrap(),
            "src/empty",
        ),
    ];
    for (what, change, name) in changes {
        let s = Stopped::at("work-restarted", "published", &[]);
        s.in_an_earlier_boot();
        change(&s);
        let before = whole(&s);
        let all = s.refuses("ws/new-staging-changed");
        assert!(all.contains(name), "{what}: {all}");
        assert_eq!(whole(&s), before, "{what}");
        let all = s.lets_go();
        assert!(all.contains(name), "{what}: {all}");
        let mut left = before;
        left.retain(|(path, _)| path != &format!("tree/{MARKER}"));
        assert_eq!(whole(&s), left, "{what}");
    }
}

/// Remove `link` if it is one (a junction counts as a symbolic link here).
fn unlink(link: &Path) {
    if std::fs::symlink_metadata(link).is_ok_and(|meta| meta.is_symlink()) {
        ws_sandbox::unlink_dir(link);
    }
}

/// Once the tree is whole it is not built again: what was put in it goes with
/// it, and is told.
#[test]
fn what_is_put_in_a_whole_tree_is_in_the_workspace() {
    for seam in ["branching-recorded", "registering-recorded", "published"] {
        let s = Stopped::at("work-carried", seam, &[]);
        write(&s.tree(), "mine.txt", "my notes\n");
        std::fs::write(s.tree().join("README.md"), "mine now\n").unwrap();
        let all = s.goes_on();
        assert!(all.contains("README.md, mine.txt"), "{seam}: {all}");
        let read = |name: &str| std::fs::read_to_string(s.target.join(name)).unwrap();
        assert_eq!(read("mine.txt"), "my notes\n");
        assert_eq!(read("README.md"), "mine now\n");
        assert_eq!(
            s.w.git(&s.target, &["status", "--porcelain"]),
            " M README.md\n?? mine.txt\n",
            "{seam}"
        );
        // And let go of instead, it stays where it was put.
        let s = Stopped::at("work-carried-not", seam, &[]);
        write(&s.tree(), "mine.txt", "my notes\n");
        let all = s.lets_go();
        assert!(all.contains("mine.txt"), "{seam}: {all}");
        assert!(s.tree().join("mine.txt").exists(), "{seam}: {all}");
        assert_eq!(s.has_branch(), seam != "branching-recorded", "{seam}");
    }
}

/// What is beside the tree is not in the workspace: it stays in the folder the
/// run was building in, and is told with that.
#[test]
fn what_is_put_beside_a_whole_tree_stays_there() {
    for seam in ["branching-recorded", "published"] {
        let s = Stopped::at("work-beside", seam, &[]);
        write(&s.container, "beside.txt", "my notes\n");
        let out = s.run("--continue");
        let all = said(&out);
        assert_eq!(out.code, 0, "{seam}: {all}");
        assert_eq!(s.state().as_deref(), Some("ready"), "{seam}: {all}");
        s.is_exact();
        assert!(!s.target.join("beside.txt").exists(), "{seam}: {all}");
        assert_eq!(names(&s.container), ["beside.txt"], "{seam}: {all}");
        assert!(all.contains(s.container.to_str().unwrap()), "{seam}: {all}");
        assert!(all.contains("beside.txt"), "{seam}: {all}");
        assert!(!all.contains("in the workspace as"), "{seam}: {all}");
        assert!(!all.contains("Remove-Item"), "{seam}: {all}");
    }
}

/// A kill can come when a file of ckpt's is whole and does not have its name yet.
/// The workspace is then made without it, as an unbroken run makes it.
#[test]
fn a_whole_file_without_its_name_is_not_in_the_workspace() {
    let s = Stopped::at("work-unnamed", "registering-recorded", &[]);
    let gitfile = std::fs::read(s.tree().join(".git")).unwrap();
    let unnamed = "write-1f-0123456789abcdef.tmp";
    std::fs::write(s.tree().join(unnamed), gitfile).unwrap();
    std::fs::write(s.container.join(unnamed), "placing\n").unwrap();
    let all = s.goes_on();
    s.is_exact();
    assert!(!all.contains(unnamed), "{all}");
}

/// A named stream on what is left of the folder after the tree has gone.
#[cfg(windows)]
#[test]
fn a_stream_on_the_mark_is_not_removed_with_it() {
    for flag in ["--continue", "--abandon"] {
        let s = Stopped::at("work-mark", "placed-recorded", &[]);
        let stream = s.container.join("placing:mine");
        std::fs::write(&stream, "hidden\n").unwrap();
        let out = s.run(flag);
        let all = said(&out);
        assert_eq!(out.code, 0, "{flag}: {all}");
        assert_eq!(std::fs::read(&stream).unwrap(), b"hidden\n", "{flag}");
        assert!(all.contains(s.container.to_str().unwrap()), "{flag}: {all}");
    }
}

/// A file that is cut short in a whole tree, with no power loss since, is
/// somebody's: it goes with the tree.
#[test]
fn a_file_that_somebody_emptied_is_not_mended() {
    let s = Stopped::at("work-emptied", "published", &[]);
    std::fs::write(s.tree().join("README.md"), "").unwrap();
    let all = s.goes_on();
    assert!(all.contains("README.md"), "{all}");
    assert_eq!(std::fs::read(s.target.join("README.md")).unwrap(), b"");
}

/// A file that a kill or a power loss cut short is the commit's still.
#[test]
fn a_tree_that_was_cut_short_is_built_again() {
    let cut: &[Damage] = &[
        ("half a file", |s| {
            let at = s.tree().join("data/blob.bin");
            let bytes = std::fs::read(&at).unwrap();
            std::fs::write(at, &bytes[..bytes.len() / 2]).unwrap();
        }),
        ("a file of zeros", |s| {
            let at = s.tree().join("data/blob.bin");
            let bytes = std::fs::read(&at).unwrap();
            std::fs::write(at, vec![0; bytes.len()]).unwrap();
        }),
        ("a page of zeros", |s| {
            let at = s.tree().join("data/blob.bin");
            let mut bytes = std::fs::read(&at).unwrap();
            bytes[4096..8192].fill(0);
            std::fs::write(at, bytes).unwrap();
        }),
        ("an empty file", |s| {
            std::fs::write(s.tree().join("lines.txt"), "").unwrap()
        }),
        ("half a file whose line ends were converted", |s| {
            std::fs::write(s.tree().join("lines.txt"), "a\r\nb").unwrap()
        }),
        ("no attributes, and files that are not there yet", |s| {
            for gone in [".gitattributes", "two.txt", "README.md"] {
                std::fs::remove_file(s.tree().join(gone)).unwrap();
            }
            std::fs::write(s.tree().join("lines.txt"), "a\r\n").unwrap();
        }),
        ("every file of many", |s| {
            for n in 0..250 {
                std::fs::write(s.tree().join(format!("many/{n}.txt")), "").unwrap();
            }
        }),
        ("no folder at all", |s| {
            std::fs::remove_dir_all(s.tree()).unwrap()
        }),
    ];
    for seam in ["staged-private", "branch-made", "published"] {
        for (what, damage) in cut {
            let w = World::new("work-cut");
            write(
                &w.proj(),
                ".gitattributes",
                "*.txt text eol=crlf\n*.bin binary\n",
            );
            write(&w.proj(), "lines.txt", "a\nb\nc\n");
            for n in 0..250 {
                write(&w.proj(), &format!("many/{n}.txt"), &format!("{n}\n"));
            }
            w.git(&w.proj(), &["add", "-A"]);
            w.git(&w.proj(), &["commit", "-q", "-m", "crlf"]);
            let s = Stopped::in_world(w, seam, &[]);
            s.in_an_earlier_boot();
            damage(&s);
            s.goes_on();
            s.is_exact();
            eprintln!("{seam}: {what}: built again");
        }
    }
    // And what is left of one is ckpt's to remove: after a power loss, or of a
    // checkout that was killed under way, before the marker was there.
    for killed in [false, true] {
        for flag in ["--abandon", "--continue"] {
            let s = Stopped::at("work-cut-abandoned", "staged-private", &[]);
            if killed {
                std::fs::remove_file(s.tree().join(MARKER)).unwrap();
            } else {
                s.in_an_earlier_boot();
            }
            std::fs::write(s.tree().join("data/blob.bin"), "\u{1}\u{2}bin").unwrap();
            std::fs::remove_file(s.tree().join("two.txt")).unwrap();
            if flag == "--abandon" {
                s.lets_go();
                s.nothing_left();
            } else {
                s.goes_on();
                s.is_exact();
            }
        }
    }
}

/// The same in the private registration, which git never reads.
#[test]
fn what_is_put_in_the_private_registration_is_kept() {
    let changes: &[Damage] = &[
        ("a file", |s| write(&s.private, "mine.txt", "mine\n")),
        ("a link", |s| {
            let aside = s.w.base.join("aside");
            std::fs::rename(&s.private, &aside).unwrap();
            ws_sandbox::link_dir(&aside, &s.private);
        }),
        ("another file in its place", |s| {
            std::fs::remove_dir_all(&s.private).unwrap();
            std::fs::write(&s.private, "mine\n").unwrap();
        }),
    ];
    for seam in ["staged-private", "registering-recorded"] {
        for (what, change) in changes {
            let s = Stopped::at("work-private", seam, &[]);
            change(&s);
            let all = s.refuses("ws/new-staging-changed");
            assert!(all.contains(s.private.to_str().unwrap()), "{what}: {all}");
            let all = s.lets_go();
            assert!(all.contains(s.private.to_str().unwrap()), "{what}: {all}");
            assert!(std::fs::symlink_metadata(&s.private).is_ok(), "{what}");
            assert!(!s.container.exists(), "{what}: {all}");
            unlink(&s.private);
            if *what == "a link" {
                assert!(s.w.base.join("aside/HEAD").exists(), "not followed");
            }
        }
    }
}

/// What somebody stages in a half-made workspace is in its index alone.
#[test]
fn what_was_staged_in_the_hidden_tree_is_found() {
    let s = Stopped::at("work-staged", "published", &[]);
    write(&s.tree(), "staged.txt", "mine\n");
    let index = format!(
        "--git-dir={}",
        s.w.proj().join(".git/worktrees/slot-01").display()
    );
    let tree = format!("--work-tree={}", s.tree().display());
    s.w.git(&s.w.proj(), &[&index, &tree, "add", "staged.txt"]);
    let all = s.lets_go();
    assert!(all.contains("staged.txt"), "{all}");
    assert!(s.tree().join("staged.txt").exists(), "{all}");
}

/// Neither way of making a workspace fills the folder of a submodule, and Git
/// does not look into one: what is there is somebody's.
#[test]
fn what_is_put_in_the_folder_of_a_submodule_is_somebodys() {
    let world = || {
        let w = World::new("work-submodule");
        let head = w.git(&w.proj(), &["rev-parse", "HEAD"]);
        let entry = format!("160000,{},deps/sub", head.trim());
        w.git(&w.proj(), &["update-index", "--add", "--cacheinfo", &entry]);
        w.git(&w.proj(), &["commit", "-q", "-m", "a submodule"]);
        w
    };
    for (seam, restarted) in [
        ("staged-private", false),
        ("published", true),
        ("published", false),
    ] {
        let at = format!("{seam}, restarted {restarted}");
        for change in ["none", "a file", "a folder", "a file in its place"] {
            let s = Stopped::in_world(world(), seam, &[]);
            let sub = s.tree().join("deps/sub");
            assert!(sub.is_dir(), "{at}");
            if restarted {
                s.in_an_earlier_boot();
            }
            match change {
                "none" => {
                    s.goes_on();
                    let made = s.target.join("deps/sub");
                    assert!(names(&made).is_empty(), "{at}");
                    continue;
                }
                "a file" => write(&sub, "mine.txt", "mine\n"),
                "a folder" => std::fs::create_dir(sub.join("mine")).unwrap(),
                _ => {
                    std::fs::remove_dir(&sub).unwrap();
                    std::fs::write(&sub, "mine\n").unwrap();
                }
            }
            let name = match change {
                "a file" => "deps/sub/mine.txt",
                "a folder" => "deps/sub/mine",
                _ => "deps/sub",
            };
            let before = whole(&s);
            if seam == "staged-private" {
                let all = s.refuses("ws/new-staging-changed");
                assert!(all.contains(name), "{at}, {change}: {all}");
                assert_eq!(whole(&s), before, "{at}, {change}");
            }
            let all = s.lets_go();
            assert!(all.contains(name), "{at}, {change}: {all}");
            let mut left = before;
            left.retain(|(path, _)| path != &format!("tree/{MARKER}"));
            assert_eq!(whole(&s), left, "{at}, {change}");
        }
    }
}
