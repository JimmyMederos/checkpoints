//! What is at the target, or appears there while the restore runs, is the
//! owner's: it is not touched, not even an empty folder.

use super::holder::ForeignPoint;
use super::*;
use checkpoint_fs::WinRootedDir;

/// When `path` was written, and its number in the change journal, which any
/// change moves: one of its access list or its streams too.
fn untouched_mark(path: &Path) -> (i64, i64) {
    let parent = WinRootedDir::open(path.parent().unwrap()).unwrap();
    let entries = std::fs::read_dir(path.parent().unwrap()).unwrap();
    let mut names = entries.map(|e| e.unwrap().file_name().into_string().unwrap());
    let wanted = path.file_name().unwrap().to_str().unwrap();
    let name = names
        .find(|name| name.eq_ignore_ascii_case(wanted))
        .unwrap();
    let name = name.as_str();
    let facts = parent.ntfs_facts(name).unwrap().unwrap();
    (
        facts.change_time,
        facts.usn.expect("the volume has a journal"),
    )
}

fn other_case(at: &Path) -> PathBuf {
    at.with_file_name(at.file_name().unwrap().to_ascii_uppercase())
}

/// Put something at `at`; returns how it is taken away again.
type Thing = (&'static str, fn(&Path), fn(&Path));

const THINGS: [Thing; 5] = [
    (
        "an empty folder",
        |at| std::fs::create_dir(at).unwrap(),
        |at| std::fs::remove_dir(at).unwrap(),
    ),
    (
        "a file",
        |at| std::fs::write(at, "the owner's\n").unwrap(),
        |at| std::fs::remove_file(at).unwrap(),
    ),
    (
        "a folder in use",
        |at| write(at, "mine.txt", "the owner's\n"),
        |at| std::fs::remove_dir_all(at).unwrap(),
    ),
    (
        "a junction to nothing",
        |at| {
            let to = at.with_file_name("was-there");
            std::fs::create_dir(&to).unwrap();
            ws_sandbox::link_dir(&to, at);
            std::fs::remove_dir(&to).unwrap();
        },
        |at| ws_sandbox::unlink_dir(at),
    ),
    (
        "an empty folder in other letter case",
        |at| std::fs::create_dir(other_case(at)).unwrap(),
        |at| std::fs::remove_dir(at).unwrap(),
    ),
];

#[test]
fn what_is_there_already_is_left_as_it_is() {
    for (what, put, take) in THINGS {
        let gone = plain("target-taken");
        put(&gone.w.tree);
        let mark = untouched_mark(&gone.w.tree);
        let said = gone.refused("ws/restore-target-exists");
        assert_eq!(untouched_mark(&gone.w.tree), mark, "{what}");
        if what.starts_with("an empty folder") {
            let command = shell::starting(&said, "[IO.Directory]::Delete(")[0];
            // What landed in it since is not removed, and nothing is asked.
            write(&gone.w.tree, "landed.txt", "the owner's\n");
            let out = shell::pasted(&gone.sb().0, command);
            assert!(!out.stderr.trim().is_empty(), "nothing said");
            let landed = gone.w.tree.join("landed.txt");
            assert_eq!(std::fs::read(&landed).unwrap(), b"the owner's\n");
            std::fs::remove_file(landed).unwrap();
            run("attrib", &[&"+H", &gone.w.tree]);
            let out = shell::pasted(&gone.sb().0, command);
            assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        } else {
            take(&gone.w.tree);
        }
        gone.comes_back();
    }
}

/// Windows removes no read-only folder by that command: it says so first.
#[test]
fn an_empty_folder_that_is_read_only() {
    let gone = plain("target-read-only");
    std::fs::create_dir(&gone.w.tree).unwrap();
    run("attrib", &[&"+R", &gone.w.tree]);
    let said = gone.refused("ws/restore-target-exists");
    assert!(said.contains("read-only"), "{said}");
    run("attrib", &[&"-R", &gone.w.tree]);
    std::fs::remove_dir(&gone.w.tree).unwrap();
    gone.comes_back();
}

/// A link is told as a link, also one that leads to a workspace.
#[test]
fn a_link_to_another_workspace_is_called_a_link() {
    let gone = plain("target-link");
    let other = gone.sb().ws_dir().join("second").join("beta");
    write(&other, "other.txt", "another\n");
    gone.sb().adopt(&other);
    ws_sandbox::link_dir(&other, &gone.w.tree);
    let said = gone.refused("ws/restore-target-exists");
    assert!(said.contains("is a link"), "{said}");
    ws_sandbox::unlink_dir(&gone.w.tree);
    gone.comes_back();
}

/// A folder that looks empty and is not: a named stream of its own.
#[test]
fn an_empty_folder_keeps_its_stream_and_its_access_list() {
    let gone = plain("target-stream");
    std::fs::create_dir(&gone.w.tree).unwrap();
    let stream = format!("{}:note", gone.w.tree.display());
    std::fs::write(&stream, "the owner's\n").unwrap();
    run("icacls", &[&gone.w.tree, &"/grant", &"*S-1-5-32-545:(RX)"]);
    let access = run("icacls", &[&gone.w.tree]);
    gone.refused("ws/restore-target-exists");
    assert_eq!(std::fs::read_to_string(&stream).unwrap(), "the owner's\n");
    assert_eq!(run("icacls", &[&gone.w.tree]), access);
}

#[test]
fn a_folder_that_cannot_be_listed_is_not_called_empty() {
    let gone = plain("target-unread");
    write(&gone.w.tree, "mine.txt", "the owner's\n");
    let guard = ws_sandbox::unreadable(&gone.w.tree).unwrap();
    let out = gone.restore(&["--yes"]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert_eq!(refusal(&out).0, "ws/path-unreadable");
    drop(guard);
    let mine = std::fs::read_to_string(gone.w.tree.join("mine.txt")).unwrap();
    assert_eq!(mine, "the owner's\n");
    gone.still_gone();
}

/// Not a folder to write in, and not a link ckpt knows.
#[test]
fn a_reparse_point_is_left_alone() {
    let gone = plain("target-foreign");
    std::fs::create_dir(&gone.w.tree).unwrap();
    let point = ForeignPoint::set(&gone.w.tree);
    let out = gone.restore(&["--yes"]);
    assert_ne!(out.code, 0, "{}", out.stdout);
    drop(point);
    assert!(std::fs::read_dir(&gone.w.tree).unwrap().next().is_none());
    gone.still_gone();
}

/// With and without Git, after the plan and right before the tree is placed:
/// the restore ends, its own work is taken away again, and the rescue is kept.
#[test]
fn what_appears_while_the_restore_runs_is_left_as_it_is() {
    for with_git in [false, true] {
        for (what, put, take) in THINGS {
            for seam in [INTENT, STAGED] {
                let gone = match with_git {
                    true => linked("target-race-git"),
                    false => plain("target-race"),
                };
                let at = &gone.w.tree;
                let mut mark = None;
                let out = gone.paused(&[], seam, || {
                    put(at);
                    mark = Some((untouched_mark(at), std::fs::read(at).ok()));
                });
                let (code, message) = refusal(&out);
                let case = format!("{what}, git {with_git}, {seam}: {message}");
                assert_eq!(code, "ws/restore-target-appeared", "{case}");
                let now = (untouched_mark(at), std::fs::read(at).ok());
                assert_eq!(Some(now), mark, "{case}");
                gone.still_gone();
                if with_git {
                    let project = gone.sb().project();
                    let trees = git(&project, &["worktree", "list", "--porcelain"]);
                    assert_eq!(trees.matches("worktree ").count(), 1, "{case}: {trees}");
                }
                take(at);
                gone.comes_back();
            }
        }
    }
}

/// The folder that the tree goes into is another one by then, or no longer one
/// for workspaces.
#[test]
fn what_happens_to_the_folder_above_while_the_restore_runs() {
    for with_git in [false, true] {
        for (seam, change) in [
            (INTENT, "open"),
            (INTENT, "moved"),
            (INTENT, "linked"),
            (STAGED, "open"),
            (STAGED, "cloud"),
            (STAGED, "moved"),
            (STAGED, "linked"),
        ] {
            let gone = match with_git {
                true => linked("target-above-git"),
                false => plain("target-above"),
            };
            let parent = gone.parent().to_path_buf();
            let away = parent.with_file_name("moved-away");
            let mut held = false;
            let out = gone.paused(&[], seam, || match change {
                "open" => open_to_all(&parent),
                "cloud" => {
                    run("attrib", &[&"+O", &parent]);
                }
                _ => {
                    // Not while the run has the staged tree in it open.
                    held = std::fs::rename(&parent, &away).is_err();
                    assert!(!held || seam == STAGED);
                    if change == "linked" && !held {
                        ws_sandbox::link_dir(&away, &parent);
                    }
                }
            });
            if held {
                assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
                gone.is_back_at(&gone.w.tree);
                continue;
            }
            let (code, message) = refusal(&out);
            let case = format!("{change}, git {with_git}, {seam}: {code} {message}");
            let wanted: &[&str] = match change {
                "open" => &["ws/restore-parent-unsafe"],
                "cloud" => &["ws/restore-cloud-sync"],
                _ => &["ws/restore-parent-moved"],
            };
            assert!(wanted.contains(&code.as_str()), "{case}");
            for folder in [&parent, &away] {
                let there = std::fs::read_dir(folder).into_iter().flatten();
                let left: Vec<_> = there.map(|e| e.unwrap().file_name()).collect();
                assert!(!left.iter().any(|name| name == "alpha"), "{case}");
            }
            match change {
                "open" => closed_again(&parent),
                "cloud" => {
                    run("attrib", &[&"-O", &parent]);
                }
                _ => {
                    if change == "linked" {
                        ws_sandbox::unlink_dir(&parent);
                    }
                    std::fs::rename(&away, &parent).unwrap();
                }
            }
            // Whatever the record says now, the next run brings it back.
            let out = gone.restore(&["--yes"]);
            assert_eq!(out.code, 0, "{case}: {}{}", out.stdout, out.stderr);
            assert_eq!(work_in(&gone.w.tree), gone.work, "{case}");
            assert_eq!(gone.w.state(), "ready", "{case}");
        }
    }
}
