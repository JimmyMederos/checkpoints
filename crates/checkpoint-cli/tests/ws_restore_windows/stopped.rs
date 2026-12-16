//! Killed at any step, the next command finishes the restore or undoes it, and
//! the commands that ckpt prints run as they are printed. A program in the way
//! stops it for a while at the most.

use std::time::{Duration, Instant};

use super::holder::{Break, Hold, Holder, Lease, GENERIC_READ};
use super::world::{READ_WRITE_SHARE, SHARE_ALL};
use super::*;

/// Every seam, and whether the tree stands at its target there.
const SEAMS: [(&str, bool); 11] = [
    ("intent-recorded-nothing-staged", false),
    ("files-written-unverified", false),
    ("staged-recorded-unplaced", false),
    ("placed-record-unfinished", true),
    ("registering-recorded", false),
    ("published", false),
    ("sentinel-written", false),
    ("placing-recorded", false),
    ("renamed-unrecorded", true),
    ("placed-recorded", true),
    ("staging-cleared", true),
];

/// Those only one of the two kinds comes by.
fn reached(seam: &str, with_git: bool) -> bool {
    match seam {
        "placed-record-unfinished" => !with_git,
        "registering-recorded"
        | "published"
        | "sentinel-written"
        | "placing-recorded"
        | "renamed-unrecorded"
        | "placed-recorded" => with_git,
        _ => true,
    }
}

#[test]
fn the_commands_that_ws_list_gives_finish_or_undo_it() {
    for (seam, placed) in SEAMS {
        for with_git in [false, true] {
            if !reached(seam, with_git) {
                continue;
            }
            for flag in ["--yes", "--abandon"] {
                // A quote in every path, and a space (the folder for tests).
                let gone = match with_git {
                    true => linked("stopped-it's-git"),
                    false => plain("stopped-it's"),
                };
                let case = format!("{seam}, git {with_git}, {flag}");
                gone.killed(&[], &format!("ws-restore:{seam}"));
                assert_eq!(gone.w.tree.exists(), placed, "{case}");
                let listed = gone.sb().ckpt(&["ws", "list"]);
                assert!(listed.stdout.contains("RESTORING"), "{}", listed.stdout);
                let commands = shell::advised(&listed.stdout, flag);
                assert_eq!(commands.len(), 1, "{case}: {}", listed.stdout);
                // From a folder that has nothing to do with it.
                let done = shell::pasted(&gone.sb().0, commands[0]);
                let said = format!("{case}: {}{}", done.stdout, done.stderr);
                if flag == "--yes" {
                    assert_eq!(done.code, 0, "{said}");
                    assert_eq!(gone.w.state(), "ready", "{said}");
                } else if placed && !with_git {
                    // Its files are there: it is finished, not undone.
                    assert_eq!(done.code, 1, "{said}");
                    assert!(said.contains("ws/restore-placed"), "{said}");
                    let finish = shell::advised(&done.stderr, "--yes");
                    assert_eq!(finish.len(), 1, "{said}");
                    let done = shell::pasted(&gone.sb().0, finish[0]);
                    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
                    assert_eq!(gone.w.state(), "ready", "{said}");
                } else {
                    assert_eq!(done.code, 0, "{said}");
                    assert_eq!(gone.w.state(), "reclaimed", "{said}");
                    assert!(rescue_stamped(&gone), "{said}");
                    let again = shell::advised(&done.stdout, "--dry-run");
                    assert_eq!(again.len(), 1, "{said}");
                    let plan = shell::pasted(&gone.sb().0, again[0]);
                    let taken = gone.w.tree.exists();
                    assert_eq!(plan.code, i32::from(taken), "{}", plan.stdout);
                    if taken {
                        // The files were there, and are kept.
                        assert_eq!(work_in(&gone.w.tree), gone.work, "{said}");
                        continue;
                    }
                    let out = gone.restore(&["--yes"]);
                    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
                }
                assert_eq!(work_in(&gone.w.tree), gone.work, "{said}");
            }
        }
    }
}

/// An attempt beside another target left its container there. The next
/// restore is not about it, and is resumed or undone all the same.
#[test]
fn what_an_attempt_somewhere_else_left() {
    for flag in ["--yes", "--abandon"] {
        let gone = plain("stopped-elsewhere");
        let other = gone.sb().ws_dir().join("other");
        std::fs::create_dir(&other).unwrap();
        let to = other.join("alpha");
        let to = ["--to", to.to_str().unwrap()];
        gone.killed(&to, "ws-restore:staged-recorded-unplaced");
        let left = containers(&other);
        assert_eq!(left.len(), 1);
        let out = gone.restore(&["--abandon"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        gone.killed(&[], "ws-restore:files-written-unverified");
        let out = gone.restore(&[flag]);
        assert_eq!(out.code, 0, "{flag}: {}{}", out.stdout, out.stderr);
        assert_eq!(containers(&other), left, "nobody removes it");
        if flag == "--yes" {
            assert_eq!(work_in(&gone.w.tree), gone.work);
        } else {
            assert_eq!(gone.w.state(), "reclaimed");
        }
    }
}

/// The folder it was being restored into is gone, with the container: it is let
/// go of, and comes back once there is a folder again.
#[test]
fn the_folder_above_was_removed() {
    for (with_git, seam) in [
        (false, "ws-restore:staged-recorded-unplaced"),
        (true, "ws-restore:registering-recorded"),
        (true, "ws-restore:published"),
        (true, "ws-restore:placing-recorded"),
    ] {
        let gone = match with_git {
            true => linked("stopped-parent-git"),
            false => plain("stopped-parent"),
        };
        gone.killed(&[], seam);
        std::fs::remove_dir_all(gone.parent()).unwrap();
        let (_, message) = refusal(&gone.restore(&["--yes"]));
        let out = gone.restore(&["--abandon"]);
        assert_eq!(
            out.code, 0,
            "{seam}: {message}: {}{}",
            out.stdout, out.stderr
        );
        assert_eq!(gone.w.state(), "reclaimed", "{seam}");
        std::fs::create_dir(gone.parent()).unwrap();
        let out = gone.restore(&["--yes"]);
        assert_eq!(out.code, 0, "{seam}: {}{}", out.stdout, out.stderr);
        assert_eq!(work_in(&gone.w.tree), gone.work, "{seam}");
    }
}

/// A program has a file of the container open when the tree is placed. Windows
/// moves no folder then; nothing is lost, and it works once that ended.
#[test]
fn a_program_that_has_a_staged_file_open() {
    for with_git in [false, true] {
        let gone = match with_git {
            true => linked("stopped-held-git"),
            false => plain("stopped-held"),
        };
        let mut program = None;
        let started = Instant::now();
        let out = gone.paused(&[], STAGED, || {
            let tree = containers(gone.parent()).remove(0).join("tree");
            let held = tree.join(if with_git {
                "src/main.rs"
            } else {
                "src/lib.rs"
            });
            program = Some(Holder::new(
                Hold::Open(GENERIC_READ, READ_WRITE_SHARE),
                &held,
            ));
        });
        let took = started.elapsed();
        assert!(took < Duration::from_secs(130), "{took:?}");
        let (code, message) = refusal(&out);
        assert_eq!(code, "ws/restore-place-failed", "{message}");
        assert!(message.contains("close that program"), "{message}");
        assert!(!gone.w.tree.exists());
        // Nobody waits for it: the store is free.
        let out = gone.sb().ckpt(&["ws", "list"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        program.unwrap().release();
        let out = gone.restore(&["--yes"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert_eq!(work_in(&gone.w.tree), gone.work);
        assert_eq!(gone.w.state(), "ready");
    }
}

/// A program that Windows asks to let go of a file, and that never answers, is
/// waited for no longer than one wait lasts.
#[test]
fn a_program_that_never_lets_go() {
    let gone = plain("stopped-lease");
    let mut program = None;
    let started = Instant::now();
    let out = gone.paused(&[], STAGED, || {
        let tree = containers(gone.parent()).remove(0).join("tree");
        let hold = Hold::Lease(Lease::ReadHandle, Break::Ignored);
        program = Some(Holder::new(hold, &tree.join("src/lib.rs")));
    });
    let took = started.elapsed();
    assert!(took < Duration::from_secs(130), "{took:?}");
    program.unwrap().release();
    if out.code != 0 {
        assert!(!gone.w.tree.exists());
        let out = gone.restore(&["--yes"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    }
    assert_eq!(work_in(&gone.w.tree), gone.work);
    assert_eq!(gone.w.state(), "ready");
}

/// One that only reads, and shares everything, stops nothing for good.
#[test]
fn a_program_that_reads_the_rescue_or_the_folder_above() {
    let gone = plain("stopped-reader");
    let above = Holder::new(Hold::Cwd, gone.parent());
    let record = format!("{}.json", gone.w.id);
    let record = gone.sb().store().join("workspaces").join(record);
    let reads = Holder::new(Hold::Open(GENERIC_READ, SHARE_ALL), &record);
    gone.comes_back();
    reads.release();
    above.release();
}

/// Other commands are not kept waiting by a restore, and a second one, a
/// reclaim and a new workspace of its name refuse or go on.
#[test]
fn other_commands_while_a_restore_runs() {
    let gone = plain("stopped-beside");
    let sb = gone.sb();
    let out = gone.paused(&[], STAGED, || {
        let started = Instant::now();
        let saved = sb.ckpt(&["save", "--files"]);
        assert_eq!(saved.code, 0, "{}{}", saved.stdout, saved.stderr);
        let listed = sb.ckpt(&["ws", "list"]);
        assert_eq!(listed.code, 0, "{}{}", listed.stdout, listed.stderr);
        for flag in ["--yes", "--dry-run", "--abandon"] {
            let (code, message) = refusal(&gone.restore(&[flag]));
            assert_eq!(code, "ws/restore-busy", "{flag}: {message}");
        }
        let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes"]);
        assert_ne!(out.code, 0, "{}", out.stdout);
        std::fs::create_dir(&gone.w.tree).unwrap();
        let out = sb.ckpt(&["ws", "adopt", gone.w.tree.to_str().unwrap()]);
        assert_ne!(out.code, 0, "{}", out.stdout);
        std::fs::remove_dir(&gone.w.tree).unwrap();
        assert!(started.elapsed() < Duration::from_secs(60));
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    gone.is_back_at(&gone.w.tree);
}

/// A workspace that a stale run took away comes back too: while it is in
/// quarantine with `--move-back`, and once it was deleted with a restore. The
/// proof that nobody used it begins anew there.
#[test]
fn through_quarantine_and_purge_and_back() {
    let w = World::new("stopped-stale");
    let work = work_in(&w.tree);
    let stale = |more: &[&str]| {
        let args = [&["ws", "reclaim", "--stale", "--json"], more].concat();
        w.sb.ckpt(&args)
    };
    stale(&["--yes", "--idle", "0s", "--grace", "0s"]);
    assert_eq!(w.state(), "quarantined");
    let (code, message) = refusal(&w.sb.ckpt(&["ws", "restore", "alpha", "--yes", "--json"]));
    assert_eq!(code, "ws/restore-quarantined", "{message}");
    let back = shell::advised(&message, "--move-back");
    assert_eq!(back.len(), 1, "{message}");
    let done = shell::pasted(&w.sb.0, back[0]);
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    stale(&["--yes", "--idle", "0s", "--grace", "0s"]);
    stale(&["--yes", "--purge-only"]);
    assert_eq!(w.state(), "reclaimed");
    let gone = Gone { w, work };
    gone.comes_back();

    let verdict = |idle: &str| {
        let args = ["ws", "reclaim", "--stale", "--dry-run", "--json", "--idle"];
        let doc = json(&gone.sb().ckpt(&[&args[..], &[idle]].concat()));
        let row = &get(&doc, &["workspaces"]).as_array().unwrap()[0];
        text(row, &["verdict"]).to_string()
    };
    assert_ne!(verdict("1h"), "candidate");
    std::thread::sleep(Duration::from_millis(2_500));
    assert_eq!(verdict("2s"), "candidate");
    assert_ne!(verdict("1h"), "candidate");
}

/// Another workspace has the name by now: what ckpt prints is about this one.
#[test]
fn another_workspace_has_the_name() {
    let gone = plain("stopped-name");
    let sb = gone.sb();
    let other = sb.ws_dir().join("second").join("alpha");
    write(&other, "other.txt", "another\n");
    let theirs = sb.adopt(&other);
    assert_eq!(text(&sb.record(&theirs), &["name"]), "alpha");
    gone.refused("ws/restore-name-taken");
    let name = ["--name", "beta"];
    for flag in ["--abandon", "--yes"] {
        gone.killed(&name, "ws-restore:staged-recorded-unplaced");
        let listed = sb.ckpt(&["ws", "list"]).stdout;
        let commands = shell::advised(&listed, flag);
        assert_eq!(commands.len(), 1, "{listed}");
        assert!(commands[0].contains(&gone.w.id), "{listed}");
        let done = shell::pasted(&sb.0, commands[0]);
        assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
        if flag == "--abandon" {
            let again = shell::advised(&done.stdout, "--dry-run");
            assert!(again[0].contains(&gone.w.id), "{}", done.stdout);
        }
    }
    assert_eq!(work_in(&gone.w.tree), gone.work);
    assert_eq!(text(&sb.record(&gone.w.id), &["name"]), "beta");
    assert_eq!(text(&sb.record(&theirs), &["state"]), "ready");
    assert_eq!(work_in(&other)["other.txt"], b"another\n");
}

/// The tree that was placed is gone, and a copy of it, marker and all, is in
/// its place: that is the owner's, and not what the restore placed.
#[test]
fn a_copy_in_the_place_of_the_tree() {
    let gone = plain("stopped-copy");
    gone.killed(&[], "ws-restore:placed-record-unfinished");
    let copy = gone.parent().join("copy");
    std::fs::create_dir(&copy).unwrap();
    for name in [MARKER, ".ckptignore"] {
        std::fs::copy(gone.w.tree.join(name), copy.join(name)).unwrap();
    }
    std::fs::remove_dir_all(&gone.w.tree).unwrap();
    std::fs::rename(&copy, &gone.w.tree).unwrap();
    let before = everything(&gone.w.tree);
    let (code, message) = refusal(&gone.restore(&["--yes"]));
    assert_eq!(code, "ws/restore-target-adopted", "{message}");
    same(&everything(&gone.w.tree), &before);
    let undo = shell::advised(&message, "--abandon");
    let done = shell::pasted(&gone.sb().0, undo[0]);
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    same(&everything(&gone.w.tree), &before);
}

/// The folder above got other letter case meanwhile: it is the same folder.
#[test]
fn the_folder_above_in_other_letter_case() {
    for seam in ["ws-restore:registering-recorded", "ws-restore:published"] {
        let gone = linked("stopped-case");
        gone.killed(&[], seam);
        let parent = gone.parent().to_path_buf();
        let upper = parent.file_name().unwrap().to_ascii_uppercase();
        std::fs::rename(&parent, parent.with_file_name(upper)).unwrap();
        let out = gone.restore(&["--yes"]);
        assert_eq!(out.code, 0, "{seam}: {}{}", out.stdout, out.stderr);
        assert_eq!(work_in(&gone.w.tree), gone.work, "{seam}");
    }
}
