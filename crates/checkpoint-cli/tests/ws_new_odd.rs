//! A `ws new` that was killed, and what is odd about its names, its modes or the
//! repository, on Linux (docs/HAZARDS.md H165, H198).
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/advised.rs"]
mod advised;
#[path = "cli/ws_new_stopped.rs"]
mod stopped;
#[path = "cli/ws_new_support.rs"]
mod support;

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use stopped::{said, Stopped};
use support::{names, write, World};

const CHANGED: &str = "ws/new-staging-changed";

fn mode(at: &Path, mode: u32) {
    std::fs::set_permissions(at, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn raw(name: &[u8]) -> &OsStr {
    OsStr::from_bytes(name)
}

/// A project whose commit has names that are not UTF-8.
fn not_utf_8(tag: &str) -> World {
    let w = World::new(tag);
    let folder = w.proj().join(raw(b"dir-\xe9"));
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("a.txt"), "in it\n").unwrap();
    std::fs::write(w.proj().join(raw(b"caf\xe9.txt")), "coffee\n").unwrap();
    w.git(&w.proj(), &["add", "-A"]);
    w.git(&w.proj(), &["commit", "-q", "-m", "odd names"]);
    w
}

#[test]
fn names_that_are_not_utf_8_are_the_commits_too() {
    let cafe = |at: &Path| at.join(raw(b"caf\xe9.txt"));
    for seam in ["staged-private", "published"] {
        // Nobody touched it: both verbs end it.
        let s = Stopped::in_world(not_utf_8("odd-same"), seam, &[]);
        s.goes_on();
        let inside = s.target.join(raw(b"dir-\xe9")).join("a.txt");
        assert_eq!(std::fs::read(inside).unwrap(), b"in it\n", "{seam}");
        assert_eq!(std::fs::read(cafe(&s.target)).unwrap(), b"coffee\n");
        assert_eq!(s.w.git(&s.target, &["status", "--porcelain"]), "", "{seam}");
        let s = Stopped::in_world(not_utf_8("odd-same-not"), seam, &[]);
        s.lets_go();
        s.nothing_left();
        // Cut short, it is built again.
        let s = Stopped::in_world(not_utf_8("odd-cut"), seam, &[]);
        s.in_an_earlier_boot();
        std::fs::write(cafe(&s.tree()), "cof").unwrap();
        s.goes_on();
        assert_eq!(std::fs::read(cafe(&s.target)).unwrap(), b"coffee\n");
        // Somebody's: nothing is removed, the other files included.
        for new in [false, true] {
            let s = Stopped::in_world(not_utf_8("odd-mine"), seam, &[]);
            let mine = match new {
                false => cafe(&s.tree()),
                true => s.tree().join(raw(b"mine-\xff.txt")),
            };
            std::fs::write(&mine, "mine\n").unwrap();
            if seam == "staged-private" {
                s.refuses(CHANGED);
            }
            let all = s.lets_go();
            let named = if new { "mine-" } else { "caf" };
            assert!(all.contains(named), "{seam}: {all}");
            assert_eq!(std::fs::read(&mine).unwrap(), b"mine\n", "{seam}");
            assert!(s.tree().join("README.md").exists(), "{seam}: {all}");
        }
    }
}

/// Git is asked for what a file was by a line that has its name. One that such a
/// line cannot carry is not compared: cut short or somebody's, it is kept.
#[test]
fn a_name_that_git_cannot_be_asked_by_is_not_taken_for_cut_short() {
    for name in ["a\nb.txt", "a\rb.txt", " lead.txt"] {
        let world = || {
            let w = World::new("odd-line");
            std::fs::write(w.proj().join(name), "the commit's\n").unwrap();
            w.git(&w.proj(), &["add", "-A"]);
            w.git(&w.proj(), &["commit", "-q", "-m", "a line"]);
            w
        };
        // Nobody touched it.
        for restarted in [false, true] {
            let s = Stopped::in_world(world(), "staged-private", &[]);
            if restarted {
                s.in_an_earlier_boot();
            }
            s.goes_on();
            let whole = std::fs::read(s.target.join(name)).unwrap();
            assert_eq!(whole, b"the commit's\n", "{name:?}");
        }
        // What Git answers to `a`, and to `b.txt` after it.
        let s = Stopped::in_world(world(), "published", &[]);
        s.in_an_earlier_boot();
        let mine = "the commit's\n\nb.txt";
        std::fs::write(s.tree().join(name), mine).unwrap();
        let out = s.run("--continue");
        assert_eq!(out.code_word(), "ws/new-git-unanswered", "{}", said(&out));
        let all = s.lets_go();
        assert!(all.contains("cannot be told"), "{name:?}: {all}");
        let left = std::fs::read_to_string(s.tree().join(name)).unwrap();
        assert_eq!(left, mine, "{name:?}: {all}");
        assert!(s.tree().join("README.md").exists(), "{name:?}: {all}");
    }
}

/// No kill and no power loss makes a program of a file, or a file of a link.
#[test]
fn another_kind_of_file_is_somebodys_after_a_restart_too() {
    type Change = (&'static str, fn(&Path));
    let changes: &[Change] = &[
        ("README.md", |tree| mode(&tree.join("README.md"), 0o755)),
        ("bin/run.sh", |tree| mode(&tree.join("bin/run.sh"), 0o644)),
        ("main-link", |tree| {
            std::fs::remove_file(tree.join("main-link")).unwrap();
            std::fs::write(tree.join("main-link"), "src/ma").unwrap();
        }),
    ];
    for (name, change) in changes {
        for flag in ["--continue", "--abandon"] {
            let s = Stopped::at("odd-kind", "published", &[]);
            s.in_an_earlier_boot();
            change(&s.tree());
            let before = support::snapshot(&s.container);
            let all = match flag {
                "--continue" => {
                    let all = s.refuses(CHANGED);
                    assert!(all.contains("was restarted since"), "{all}");
                    assert_eq!(support::snapshot(&s.container), before, "{name}");
                    all
                }
                _ => s.lets_go(),
            };
            assert!(all.contains(name), "{flag}: {all}");
            assert!(s.tree().join("two.txt").exists(), "{name} {flag}: {all}");
        }
    }
    // Where files do not say whether they are programs, nobody made one of it.
    let w = World::new("odd-kind-unsaid");
    w.git(&w.proj(), &["config", "core.fileMode", "false"]);
    let s = Stopped::in_world(w, "published", &[]);
    s.in_an_earlier_boot();
    std::fs::write(s.tree().join("README.md"), "the").unwrap();
    mode(&s.tree().join("README.md"), 0o755);
    s.goes_on();
    // And where Git writes a link as a file, it can be cut short.
    let w = World::new("odd-kind-links");
    w.git(&w.proj(), &["config", "core.symlinks", "false"]);
    let s = Stopped::in_world(w, "published", &[]);
    s.in_an_earlier_boot();
    std::fs::write(s.tree().join("main-link"), "src/ma").unwrap();
    s.goes_on();
    let whole = std::fs::read(s.target.join("main-link")).unwrap();
    assert_eq!(whole, b"src/main.rs");
    // There, a link is not what Git wrote, wherever it leads.
    for (leads_to, whole) in [
        ("src/main.rs", false),
        ("src/main.rs", true),
        ("two.txt", true),
    ] {
        let w = World::new("odd-kind-link");
        w.git(&w.proj(), &["config", "core.symlinks", "false"]);
        let s = Stopped::in_world(w, "staged-private", &[]);
        if !whole {
            s.goes_on();
            assert!(s
                .target
                .join("main-link")
                .symlink_metadata()
                .unwrap()
                .is_file());
            continue;
        }
        let at = s.tree().join("main-link");
        std::fs::remove_file(&at).unwrap();
        std::os::unix::fs::symlink(leads_to, &at).unwrap();
        assert!(s.refuses(CHANGED).contains("main-link"), "{leads_to}");
        assert!(s.lets_go().contains("main-link"), "{leads_to}");
        assert_eq!(std::fs::read_link(&at).unwrap(), Path::new(leads_to));
    }
}

/// The file that says that the tree is being placed, stopped while it was
/// written, has nothing of anybody's in it.
#[test]
fn ckpts_own_mark_cut_short_is_ckpts() {
    for text in ["", "plac", "placing\n"] {
        for (seam, restarted) in [("published", false), ("published", true)] {
            for flag in ["--continue", "--abandon"] {
                let s = Stopped::at("odd-mark", seam, &[]);
                if restarted {
                    s.in_an_earlier_boot();
                    // Built again, so the folder is emptied.
                    std::fs::write(s.tree().join("README.md"), "").unwrap();
                }
                write(&s.container, "write-1f-0123456789abcdef.tmp", text);
                if flag == "--continue" {
                    let all = s.goes_on();
                    assert!(!all.contains("write-1f"), "{text:?}: {all}");
                    s.is_exact();
                } else {
                    s.lets_go();
                    s.nothing_left();
                }
            }
        }
    }
    let s = Stopped::at("odd-mark-not", "published", &[]);
    write(&s.container, "write-1f-0123456789abcdef.tmp", "mine");
    assert!(s.lets_go().contains("write-1f-0123456789abcdef.tmp"));
}

/// Names that differ by case are two here.
#[test]
fn a_folder_that_differs_by_case_is_not_the_commits() {
    let s = Stopped::at("odd-case", "staged-private", &[]);
    std::fs::create_dir(s.tree().join("SRC")).unwrap();
    assert!(s.refuses(CHANGED).contains("SRC"));
    s.lets_go();
    assert!(s.tree().join("SRC").is_dir());
}

/// With a umask like 002 the tree is the group's to write in from the beginning,
/// in a folder that lets nobody in: that is as ckpt makes it. Opened to them, it
/// is not.
#[test]
fn a_tree_that_the_group_can_write_in_is_shared_once_they_get_to_it() {
    let pasted = |w: &World, flag: &str| {
        let ckpt = w.ckpt_command(&["ws", "new", "agent", flag]);
        let mut command = Command::new("sh");
        command.args(["-c", "umask 002; exec \"$0\" \"$@\""]);
        command.arg(ckpt.get_program()).args(ckpt.get_args());
        for (key, value) in ckpt.get_envs() {
            match value {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }
        let out = command.current_dir(w.proj()).output().unwrap();
        let all = [out.stdout, out.stderr].concat();
        (
            out.status.success(),
            String::from_utf8_lossy(&all).into_owned(),
        )
    };
    for (container, tree, goes_on) in [
        (0o700, 0o775, true),
        (0o755, 0o755, true),
        (0o755, 0o775, false),
        (0o711, 0o777, false),
    ] {
        for seam in ["published", "placing-recorded"] {
            let at = format!("{container:o}, {tree:o}, {seam}");
            let s = Stopped::at("odd-umask", seam, &[]);
            mode(&s.tree(), tree);
            mode(&s.container, container);
            let (ok, all) = pasted(&s.w, "--continue");
            assert_eq!(ok, goes_on, "{at}: {all}");
            if goes_on {
                s.nothing_left();
                continue;
            }
            assert!(all.contains("fs/private-dir-changed"), "{at}: {all}");
            let (ok, all) = pasted(&s.w, "--abandon");
            assert!(ok, "{at}: {all}");
            assert!(!s.target.exists(), "{at}: {all}");
            assert!(s.tree().join("README.md").exists(), "{at}: {all}");
            mode(&s.container, 0o700);
        }
    }
}

/// No command can show a path with a control character in it, so none is printed.
#[test]
fn a_path_that_no_command_can_show_gets_none() {
    let s = Stopped::at("odd\u{1b}[2Jpath", "published", &[]);
    let all = s.lets_go();
    assert!(s.has_branch(), "{all}");
    assert!(all.contains("branch agent, at "), "{all}");
    assert!(all.contains("remove it yourself"), "{all}");
    assert!(advised::starting(&all, "git -C").is_empty(), "{all}");
}

/// What is in the folder after the tree was placed keeps it, and is told.
#[test]
fn a_folder_that_stays_is_told() {
    let s = Stopped::at("odd-left", "placed-recorded", &[]);
    write(&s.container, "mine.txt", "mine\n");
    let out = s.run("--continue");
    let all = said(&out);
    assert_eq!(out.code, 0, "{all}");
    assert_eq!(s.state().as_deref(), Some("ready"), "{all}");
    assert!(all.contains(s.container.to_str().unwrap()), "{all}");
    assert!(names(&s.container).contains(&"mine.txt".to_string()));
}

/// The commands that are printed work as they are, whatever the workspace and
/// the folders are called, and for the store that was named.
#[test]
fn printed_commands_hold_with_odd_names() {
    let name = "my agent's `one` $(x)";
    let run = |w: &World, project: &Path, command: &str| {
        let bin = PathBuf::from(env!("CARGO_BIN_EXE_ckpt"));
        let path = format!(
            "{}:{}",
            bin.parent().unwrap().display(),
            std::env::var("PATH").unwrap()
        );
        let mut shell = Command::new("sh");
        shell.args(["-c", command]).current_dir(project);
        for (key, value) in w.ckpt_command(&[]).get_envs() {
            match value {
                Some(value) => shell.env(key, value),
                None => shell.env_remove(key),
            };
        }
        let out = shell.env("PATH", path).output().unwrap();
        let all = [out.stdout, out.stderr].concat();
        let all = String::from_utf8_lossy(&all).into_owned();
        assert!(out.status.success(), "{command}: {all}");
        all
    };
    for given in [false, true] {
        for flag in ["--continue", "--abandon"] {
            let w = World::new("odd `names` $(x) it's");
            let store = w.store();
            let store = store.to_str().unwrap();
            let from = if given { w.base.clone() } else { w.proj() };
            let with = |args: &[&str]| {
                let mut all = args.to_vec();
                if given {
                    all.extend(["--store", store]);
                }
                all.iter().map(|arg| arg.to_string()).collect::<Vec<_>>()
            };
            let new = with(&["ws", "new", name, "--detach"]);
            let new: Vec<&str> = new.iter().map(String::as_str).collect();
            let out = w.ckpt_crash("ws-new:placed-recorded", &new);
            assert!(out.stdout.contains("CRASH-POINT"), "{}", said(&out));
            let out = w.ckpt_in(&from, &new);
            let all = said(&out);
            assert_eq!(out.code_word(), "ws/new-interrupted", "{all}");
            let told = advised::advised(&all, flag);
            assert_eq!(told.len(), 1, "{all}");
            assert_eq!(told[0].contains("--store"), given, "{all}");
            if flag == "--continue" {
                // What is unfinished is not reclaimed, which says the same.
                let reclaim = with(&["ws", "reclaim", name]);
                let reclaim: Vec<&str> = reclaim.iter().map(String::as_str).collect();
                let said = said(&w.ckpt_in(&from, &reclaim));
                let again = advised::advised(&said, flag);
                assert_eq!(again.len(), 1, "{said}");
                let quoted = told[0].split(" --").next().unwrap();
                assert!(again[0].starts_with(quoted), "{said}");
            }
            let all = run(&w, &from, told[0]);
            if flag == "--abandon" {
                // The folder that stays can be made a workspace again.
                let told = advised::starting(&all, "ckpt ws adopt");
                assert_eq!(told.len(), 1, "{all}");
                run(&w, &from, told[0]);
            }
            let listed = w.ckpt(&["ws", "list"]);
            assert!(!listed.stdout.contains("CREATING"), "{}", said(&listed));
        }
    }
}
