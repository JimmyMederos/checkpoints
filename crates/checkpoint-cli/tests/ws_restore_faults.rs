//! The faults of `ws restore` on Linux that its port to Windows found: an empty
//! folder at the target, a restore that was let go of and begun again somewhere
//! else, a file with a name ckpt used for itself, what cannot be looked at, and
//! what a plan and a finished record say. (docs/HAZARDS.md H194 to H197)
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/ws_restore_parked.rs"]
mod parked;
#[path = "cli/ws_restore_support.rs"]
mod support;
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::path::{Path, PathBuf};

use checkpoint_format::JsonValue;
use parked::{said, Parked};
use support::{names, refused_code, Paused};
#[cfg(unix)]
use support::{staging_in, Mode};
use ws_sandbox::{get, git, json, link_dir, text, unlink_dir, write};

const INTENT: &str = "ws-restore:intent-recorded-before-staging";
const STAGED: &str = "ws-restore:staged-before-rename";
const PREPARED: &str = "ws-restore:prepared-before-publication";
const PLACING: &str = "ws-restore:placing-before-rename";

/// Every seam at which the tree of an attached restore is not placed yet.
const UNPLACED: [&str; 7] = [
    "intent-recorded-nothing-staged",
    "registration-named-nothing-staged",
    "staged-recorded-unplaced",
    "registering-recorded",
    "published",
    "sentinel-written",
    "placing-recorded",
];

fn args(gone: &Parked) -> [&str; 4] {
    ["ws", "restore", &gone.id, "--yes"]
}

/// One worktree is registered, at the place of the tree, and unlocked.
fn registered_once(gone: &Parked, case: &str) {
    let trees = gone.registered();
    assert_eq!(trees.matches("worktree ").count(), 1, "{case}: {trees}");
    assert!(
        !trees.contains("locked") && !trees.contains("prunable"),
        "{case}: {trees}"
    );
}

// ---- 1. an empty folder at the target (Windows replaces none: W51) --------

#[cfg(unix)]
mod an_empty_folder {
    use super::*;

    /// What the plan says is what the run does, with Git and without it, fresh
    /// and after every seam.
    #[test]
    fn is_replaced_as_the_plan_says() {
        for with_git in [true, false] {
            let gone = Parked::new("faults-empty", with_git);
            std::fs::create_dir(&gone.tree).unwrap();
            let plan = gone.restore(&["--dry-run"]);
            assert_eq!(plan.code, 0, "{}", said(&plan));
            assert!(
                plan.stdout.contains("it will be replaced"),
                "{}",
                plan.stdout
            );
            let never = plan.stdout.contains("nothing is ever replaced");
            assert!(!never, "{}", plan.stdout);
            let out = gone.restore(&["--yes"]);
            assert_eq!(out.code, 0, "git {with_git}: {}", said(&out));
            gone.is_back_at(&gone.tree, "fresh");
            assert_eq!(staging_in(gone.parent()), Vec::<String>::new());
            if with_git {
                registered_once(&gone, "fresh");
            }
        }
        for seam in UNPLACED {
            let gone = Parked::new("faults-empty-killed", true);
            gone.killed(&[], seam);
            std::fs::create_dir(&gone.tree).unwrap();
            let out = gone.restore(&["--yes"]);
            assert_eq!(out.code, 0, "{seam}: {}", said(&out));
            gone.is_back_at(&gone.tree, seam);
            registered_once(&gone, seam);
        }
    }

    /// Something lands in the folder after the plan: before Git knows of the
    /// restore nothing of it is left, after it the run says how to go on. The
    /// folder and what is in it stay.
    #[test]
    fn that_is_filled_meanwhile_stays() {
        for (with_git, seam) in [
            (false, STAGED),
            (true, STAGED),
            (true, PREPARED),
            (true, PLACING),
        ] {
            for end in ["--yes", "--abandon"] {
                let case = format!("git {with_git}, {seam}, {end}");
                let gone = Parked::new("faults-filled", with_git);
                std::fs::create_dir(&gone.tree).unwrap();
                let held = Paused::start(&gone.sb, seam, &args(&gone));
                write(&gone.tree, "mine.txt", "the owner's\n");
                let out = held.release();
                let case = format!("{case}: {}", said(&out));
                assert_eq!(out.code, 1, "{case}");
                assert_eq!(names(&gone.tree), ["mine.txt"], "{case}");
                if seam != PLACING {
                    assert_eq!(refused_code(&out), "ws/restore-target-appeared", "{case}");
                    assert_eq!(gone.state(), "reclaimed", "{case}");
                    assert_eq!(staging_in(gone.parent()), Vec::<String>::new(), "{case}");
                    if with_git {
                        assert_eq!(gone.registered(), "", "{case}");
                    }
                    continue;
                }
                assert_eq!(refused_code(&out), "ws/restore-placing-blocked", "{case}");
                assert!(said(&out).contains("--abandon"), "{case}");
                assert!(said(&out).contains("--yes"), "{case}");
                if end == "--yes" {
                    // Refused while it is there, and done once it is moved.
                    let out = gone.restore(&["--yes"]);
                    assert_ne!(out.code, 0, "{case}");
                    let ways = out.stderr.contains("--yes") && out.stderr.contains("--abandon");
                    assert!(
                        ways || !out.stderr.contains("placing-blocked"),
                        "{}",
                        said(&out)
                    );
                    let mine = gone.tree.join("mine.txt");
                    std::fs::rename(mine, gone.sb.0.join("mine.txt")).unwrap();
                    let out = gone.restore(&["--yes"]);
                    assert_eq!(out.code, 0, "{case}: {}", said(&out));
                    gone.is_back_at(&gone.tree, &case);
                    registered_once(&gone, &case);
                } else {
                    let out = gone.restore(&["--abandon"]);
                    assert_eq!(out.code, 0, "{case}: {}", said(&out));
                    assert_eq!(names(&gone.tree), ["mine.txt"], "{case}");
                    assert!(!gone.registered().contains("locked"), "{case}");
                    gone.comes_back_elsewhere(&case);
                }
            }
        }
    }

    /// Before anything was public, an empty folder at the target does not keep
    /// the registration from being taken back, and it stays.
    #[test]
    fn does_not_keep_a_registration_that_is_let_go_of() {
        for seam in ["registering-recorded", "published"] {
            let gone = Parked::new("faults-empty-let-go", true);
            gone.killed(&[], seam);
            std::fs::create_dir(&gone.tree).unwrap();
            let out = gone.restore(&["--abandon"]);
            assert_eq!(out.code, 0, "{seam}: {}", said(&out));
            assert_eq!(gone.registered(), "", "{seam}: {}", said(&out));
            assert_eq!(names(&gone.tree), Vec::<String>::new(), "{seam}");
            gone.comes_back_elsewhere(seam);
        }
    }

    /// An empty folder that the plan did not see is somebody's who is about to
    /// use it: it is not replaced.
    #[test]
    fn that_was_not_there_for_the_plan_stays() {
        use std::os::unix::fs::MetadataExt;
        for (with_git, seam) in [
            (false, STAGED),
            (true, STAGED),
            (true, PREPARED),
            (true, PLACING),
        ] {
            let gone = Parked::new("faults-appeared", with_git);
            let held = Paused::start(&gone.sb, seam, &args(&gone));
            std::fs::create_dir(&gone.tree).unwrap();
            let theirs = std::fs::metadata(&gone.tree).unwrap().ino();
            let out = held.release();
            let case = format!("git {with_git}, {seam}: {}", said(&out));
            assert_eq!(out.code, 1, "{case}");
            assert_eq!(
                std::fs::metadata(&gone.tree).unwrap().ino(),
                theirs,
                "{case}"
            );
            assert_eq!(names(&gone.tree), Vec::<String>::new(), "{case}");
            // The next plan sees it, says so, and the run does it.
            let out = gone.restore(&["--yes"]);
            assert_eq!(out.code, 0, "{case}: {}", said(&out));
            assert!(out.stdout.contains("it will be replaced"), "{case}");
            gone.is_back_at(&gone.tree, &case);
        }
    }
}

// ---- 2. a container beside another target ---------------------------------

/// A restore that was let go of and begun again somewhere else, and stopped
/// there too, can be finished and let go of. The first container is named by
/// both plans and by the report, and nothing in it is changed.
#[test]
fn a_restore_begun_again_somewhere_else_is_not_stuck() {
    for with_git in [true, false] {
        for seam in [
            "intent-recorded-nothing-staged",
            "staged-recorded-unplaced",
            "published",
            "placing-recorded",
            "placed-record-unfinished",
        ] {
            if with_git == (seam == "placed-record-unfinished")
                || (!with_git && ["published", "placing-recorded"].contains(&seam))
            {
                continue;
            }
            for end in ["--yes", "--abandon"] {
                let case = format!("git {with_git}, {seam}, {end}");
                let gone = Parked::new("faults-elsewhere", with_git);
                let (a, b) = (gone.sb.ws_dir().join("a"), gone.sb.ws_dir().join("b"));
                for dir in [&a, &b] {
                    std::fs::create_dir(dir).unwrap();
                }
                let (to_a, to_b) = (a.join("tree"), b.join("tree"));
                gone.killed(
                    &["--to", to_a.to_str().unwrap()],
                    "staged-recorded-unplaced",
                );
                let first = gone.container();
                assert!(first.starts_with(&a), "{first:?}");
                let out = gone.restore(&["--abandon"]);
                assert_eq!(out.code, 0, "{case}: {}", said(&out));
                let kept = support::snapshot_skipping(&first, &[], &[]);
                gone.killed(&["--to", to_b.to_str().unwrap()], seam);
                let mut out = gone.restore(&[end]);
                let case = format!("{case}: {}", said(&out));
                if seam == "placed-record-unfinished" && end == "--abandon" {
                    assert_eq!(refused_code(&out), "ws/restore-placed", "{case}");
                    out = gone.restore(&["--yes"]);
                }
                assert_eq!(out.code, 0, "{case}: {}", said(&out));
                if cfg!(unix) {
                    // (On Windows the plan that began the second one names it.)
                    let told = format!(
                        "{}{}",
                        said(&out),
                        said(&gone.restore(&["--files-only", "--dry-run"]))
                    );
                    let told = told.contains(first.to_str().unwrap());
                    assert!(told, "{case}");
                }
                assert_eq!(support::snapshot_skipping(&first, &[], &[]), kept, "{case}");
                if gone.state() == "ready" {
                    gone.is_back_at(&to_b, &case);
                } else {
                    gone.comes_back_elsewhere(&case);
                }
            }
        }
    }
}

/// A restore to `dir/ws` that was stopped while it was placing its tree and let
/// go of with something at its target: its container, with `tree` and `placing`.
fn let_go_while_placing(gone: &Parked, dir: &Path) -> PathBuf {
    std::fs::create_dir(dir).unwrap();
    let to = dir.join("ws");
    gone.killed(&["--to", to.to_str().unwrap()], "placing-recorded");
    write(&to, "mine.txt", "the owner's\n");
    let container = gone.container();
    let out = gone.restore(&["--abandon"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    assert_eq!(names(&container), ["placing", "tree"]);
    // The branch is free again.
    git(gone.repo.as_ref().unwrap(), &["worktree", "prune"]);
    assert_eq!(gone.registered(), "");
    container
}

/// What an earlier restore left beside the target, tree and mark and all, is
/// never taken for the container of the one that runs now: not when it has made
/// none yet, nor by a record in which an older ckpt put both in one list.
#[test]
fn the_container_of_an_earlier_restore_is_never_taken() {
    for end in ["--yes", "--abandon"] {
        for how in ["redirected", "nothing staged", "an older record"] {
            let gone = Parked::new("faults-earlier", true);
            let (a, b) = (gone.sb.ws_dir().join("a"), gone.sb.ws_dir().join("b"));
            let first = let_go_while_placing(&gone, &a);
            let kept = support::snapshot_skipping(&first, &[], &[]);
            let next = a.join("ws2");
            let mut went = next.clone();
            if how == "redirected" {
                std::fs::create_dir(&b).unwrap();
                went = b.join("ws");
                gone.killed(
                    &["--to", went.to_str().unwrap()],
                    "staged-recorded-unplaced",
                );
                let before = gone.sb.record(&gone.id);
                let out = gone.restore(&["--to", next.to_str().unwrap(), "--yes"]);
                assert_eq!(
                    refused_code(&out),
                    "ws/restore-path-differs",
                    "{}",
                    said(&out)
                );
                assert_eq!(gone.sb.record(&gone.id), before);
            } else {
                gone.killed(
                    &["--to", next.to_str().unwrap()],
                    "registration-named-nothing-staged",
                );
            }
            if how == "an older record" {
                support::edit_record(&gone.sb, &gone.id, |record| {
                    let mut op = record
                        .get("restore")
                        .unwrap()
                        .clone()
                        .into_object()
                        .unwrap();
                    op.remove("staging_left");
                    let path = JsonValue::from(first.to_str().unwrap());
                    op.set("staging", JsonValue::Array(vec![path]));
                    record.set("restore", JsonValue::Object(op));
                });
            }
            let mut out = gone.restore(&[end]);
            let case = format!("{how}, {end}: {}", said(&out));
            if how == "an older record" && end == "--yes" && out.code != 0 {
                // Which is whose cannot be told there: it can be let go of.
                assert!(said(&out).contains("--abandon"), "{case}");
                out = gone.restore(&["--abandon"]);
            }
            assert_eq!(out.code, 0, "{case}: {}", said(&out));
            assert_eq!(support::snapshot_skipping(&first, &[], &[]), kept, "{case}");
            if gone.state() == "ready" {
                assert_eq!(end, "--yes", "{case}");
                gone.is_back_at(&went, &case);
                registered_once(&gone, &case);
            } else {
                assert!(!next.exists(), "{case}");
                gone.comes_back_elsewhere(&case);
            }
        }
    }
}

/// Nor what an earlier attempt of the same restore left, which put the files
/// there without Git.
#[test]
fn the_container_of_an_attempt_without_git_is_never_taken() {
    let gone = Parked::new("faults-attempts", true);
    let a = gone.sb.ws_dir().join("a");
    std::fs::create_dir(&a).unwrap();
    let (one, two) = (a.join("one"), a.join("two"));
    gone.killed(
        &["--files-only", "--to", one.to_str().unwrap()],
        "staged-recorded-unplaced",
    );
    let first = gone.container();
    // Killed between the mark and the rename.
    std::fs::write(first.join("placing"), "placing\n").unwrap();
    let kept = support::snapshot_skipping(&first, &[], &[]);
    gone.killed(
        &["--to", two.to_str().unwrap()],
        "registration-named-nothing-staged",
    );
    let out = gone.restore(&["--abandon"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    assert!(!two.exists(), "{}", said(&out));
    assert!(
        said(&out).contains(first.to_str().unwrap()),
        "{}",
        said(&out)
    );
    assert_eq!(support::snapshot_skipping(&first, &[], &[]), kept);
    gone.comes_back_elsewhere("attempts");
}

/// Git knows of the registration of a stopped restore by one path. Another
/// `--to` is refused before the record is changed, and the restore goes on where
/// it began.
#[test]
fn a_registration_under_way_is_not_sent_somewhere_else() {
    for seam in [
        "registration-named-nothing-staged",
        "staged-recorded-unplaced",
        "registering-recorded",
        "published",
        "placing-recorded",
    ] {
        let gone = Parked::new("faults-redirected", true);
        gone.killed(&[], seam);
        let before = gone.sb.record(&gone.id);
        let other = gone.sb.ws_dir().join("other");
        let out = gone.restore(&["--to", other.to_str().unwrap(), "--yes"]);
        assert_eq!(
            refused_code(&out),
            "ws/restore-path-differs",
            "{seam}: {}",
            said(&out)
        );
        assert!(said(&out).contains("--abandon"), "{seam}: {}", said(&out));
        assert_eq!(gone.sb.record(&gone.id), before, "{seam}");
        let out = gone.restore(&["--yes"]);
        assert_eq!(out.code, 0, "{seam}: {}", said(&out));
        gone.is_back_at(&gone.tree, seam);
        registered_once(&gone, seam);
    }
}

// ---- 3. a name that ckpt used for itself ----------------------------------

#[test]
fn a_file_with_the_name_of_ckpts_temporary_comes_back() {
    let gone = Parked::holding("faults-own-name", true, &[(".git.ckpt-new", "mine\n")]);
    let out = gone.restore(&["--yes"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    gone.is_back_at(&gone.tree, "fresh");
    let mine = std::fs::read_to_string(gone.tree.join(".git.ckpt-new")).unwrap();
    assert_eq!(mine, "mine\n");
    registered_once(&gone, "fresh");
    // Also where the `.git` file is written by a run after the first one.
    for seam in ["registering-recorded", "published"] {
        let gone = Parked::holding("faults-own-name", true, &[(".git.ckpt-new", "mine\n")]);
        gone.killed(&[], seam);
        let out = gone.restore(&["--yes"]);
        assert_eq!(out.code, 0, "{seam}: {}", said(&out));
        gone.is_back_at(&gone.tree, seam);
        registered_once(&gone, seam);
    }
}

// ---- 5, 6. what is not there, and what cannot be looked at ----------------

/// The folder above the target became a file: nothing of the restore is there,
/// and it is let go of.
#[test]
fn a_file_in_the_place_of_the_folder_above() {
    for with_git in [true, false] {
        for seam in ["staged-recorded-unplaced", "published", "placing-recorded"] {
            if !with_git && seam != "staged-recorded-unplaced" {
                continue;
            }
            let gone = Parked::new("faults-parent-file", with_git);
            gone.killed(&[], seam);
            let away = gone.parent().with_file_name("away");
            support::rename_soon(gone.parent(), &away);
            std::fs::write(gone.parent(), "the owner's\n").unwrap();
            let out = gone.restore(&["--yes"]);
            assert_ne!(out.code, 0, "{seam}: {}", said(&out));
            let out = gone.restore(&["--abandon"]);
            assert_eq!(out.code, 0, "git {with_git}, {seam}: {}", said(&out));
            assert_eq!(std::fs::read(gone.parent()).unwrap(), b"the owner's\n");
            // A container below a file is gone, not one that cannot be read.
            let record = gone.sb.record(&gone.id);
            let kept = get(&record, &["restore", "staging"]).as_array().unwrap();
            assert!(kept.is_empty(), "git {with_git}, {seam}: {kept:?}");
            gone.comes_back_elsewhere(seam);
        }
    }
}

/// Somebody's folder that nobody may read stands where a stopped restore was
/// going. It is not the tree of the restore, which can go somewhere else.
#[cfg(unix)]
#[test]
fn a_strangers_unreadable_folder_at_the_old_target_stops_nothing() {
    if checkpoint_fs::account::effective_uid() == Some(0) {
        eprintln!("SKIP: root reads every folder");
        return;
    }
    for end in ["--yes", "--abandon"] {
        let gone = Parked::new("faults-stranger", false);
        gone.killed(&[], "staged-recorded-unplaced");
        std::fs::create_dir(&gone.tree).unwrap();
        let _unread = Mode::set(&gone.tree, 0o000, 0o755);
        if end == "--yes" {
            let to = gone.sb.ws_dir().join("elsewhere");
            let out = gone.restore(&["--to", to.to_str().unwrap(), "--yes"]);
            assert_eq!(out.code, 0, "{}", said(&out));
            gone.is_back_at(&to, end);
        } else {
            let out = gone.restore(&["--abandon"]);
            assert_eq!(out.code, 0, "{}", said(&out));
            assert!(!said(&out).contains("cannot be told"), "{}", said(&out));
            gone.comes_back_elsewhere(end);
        }
    }
}

/// A folder above a container that nobody can look into for now: the container
/// stays in the record, and is named again once it can be seen.
#[cfg(unix)]
#[test]
fn a_container_that_cannot_be_looked_at_is_not_forgotten() {
    if checkpoint_fs::account::effective_uid() == Some(0) {
        eprintln!("SKIP: root reads every folder");
        return;
    }
    for with_git in [true, false] {
        let gone = Parked::new("faults-hidden", with_git);
        let hidden = gone.sb.ws_dir().join("hidden");
        std::fs::create_dir(&hidden).unwrap();
        let there = hidden.join("tree");
        gone.killed(
            &["--to", there.to_str().unwrap()],
            "staged-recorded-unplaced",
        );
        let container = gone.container();
        let shown = container.to_str().unwrap();
        let hide = Mode::set(&hidden, 0o000, 0o755);
        let out = gone.restore(&["--abandon"]);
        let case = format!("git {with_git}: {}", said(&out));
        assert_eq!(out.code, 0, "{case}");
        assert!(out.stdout.contains(shown), "{case}");
        assert!(!said(&out).contains(support::REMOVES_A_FOLDER), "{case}");
        let plan = gone.restore(&["--files-only", "--dry-run"]);
        assert!(plan.stdout.contains(shown), "hidden: {}", said(&plan));
        drop(hide);
        let plan = gone.restore(&["--files-only", "--dry-run"]);
        assert!(plan.stdout.contains(shown), "seen: {}", said(&plan));
        assert!(
            plan.stdout.contains(support::REMOVES_A_FOLDER),
            "seen: {}",
            said(&plan)
        );
        gone.comes_back_elsewhere(&case);
    }
}

/// A container that may have held a public tree, has lost the mark that says so
/// and may not be written in: the restore is let go of all the same, and the
/// container is told without a command that removes it.
#[cfg(unix)]
#[test]
fn a_container_that_cannot_be_marked_does_not_hold_up_the_abandon() {
    if checkpoint_fs::account::effective_uid() == Some(0) {
        eprintln!("SKIP: root writes in every folder");
        return;
    }
    let gone = Parked::new("faults-unmarked", true);
    gone.killed(&[], "placing-recorded");
    let container = gone.container();
    std::fs::remove_file(container.join("placing")).unwrap();
    let read_only = Mode::set(&container, 0o500, 0o700);
    let out = gone.restore(&["--abandon"]);
    drop(read_only);
    assert_eq!(out.code, 0, "{}", said(&out));
    let shown = container.to_str().unwrap();
    assert!(said(&out).contains(shown), "{}", said(&out));
    assert!(
        !said(&out).contains(support::REMOVES_A_FOLDER),
        "{}",
        said(&out)
    );
    assert_eq!(names(&container), ["tree"]);
    // No later run names it for removal either.
    let plan = gone.restore(&["--files-only", "--dry-run"]);
    let named = plan.stdout.contains(shown) && plan.stdout.contains(support::REMOVES_A_FOLDER);
    assert!(!named, "{}", said(&plan));
    gone.comes_back_elsewhere("unmarked");
}

/// The tree stands at the target and cannot be read: whether it is the
/// restore's cannot be told. `--yes` stops, `--abandon` says so and lets go.
#[cfg(unix)]
#[test]
fn a_placed_tree_that_cannot_be_read() {
    if checkpoint_fs::account::effective_uid() == Some(0) {
        eprintln!("SKIP: root reads every folder");
        return;
    }
    for with_git in [true, false] {
        let seam = if with_git {
            "renamed-unrecorded"
        } else {
            "placed-record-unfinished"
        };
        for end in ["--yes", "--abandon"] {
            let gone = Parked::new("faults-unread", with_git);
            gone.killed(&[], seam);
            let unread = Mode::set(&gone.tree, 0o000, 0o755);
            let out = gone.restore(&[end]);
            drop(unread);
            let case = format!("git {with_git}, {end}: {}", said(&out));
            assert!(said(&out).contains("cannot be told"), "{case}");
            assert!(said(&out).contains(gone.tree.to_str().unwrap()), "{case}");
            gone.is_whole(&gone.tree, &case);
            if end == "--yes" {
                assert_ne!(out.code, 0, "{case}");
                let out = gone.restore(&["--yes"]);
                assert_eq!(out.code, 0, "{case}: {}", said(&out));
                gone.is_back_at(&gone.tree, &case);
            } else {
                assert_eq!(out.code, 0, "{case}");
                gone.comes_back_elsewhere(&case);
                gone.is_whole(&gone.tree, &case);
            }
        }
    }
}

// ---- a container that others can write in ---------------------------------

/// Others can write in the container before the tree is out of it: nothing is
/// placed from it, and it is kept.
#[cfg(unix)]
#[test]
fn a_container_that_others_can_write_in_is_not_placed_from() {
    for (with_git, seam) in [
        (false, STAGED),
        (true, STAGED),
        (true, PREPARED),
        (true, PLACING),
    ] {
        for mode in [0o770, 0o702] {
            let gone = Parked::new("faults-shared", with_git);
            let held = Paused::start(&gone.sb, seam, &args(&gone));
            let container = gone.container();
            let _shared = Mode::set(&container, mode, 0o700);
            let tree = support::snapshot_skipping(&container.join("tree"), &[], &[]);
            let out = held.release();
            let case = format!("git {with_git}, {seam}, {mode:o}: {}", said(&out));
            assert_eq!(out.code, 1, "{case}");
            assert!(said(&out).contains("fs/private-dir-changed"), "{case}");
            assert!(said(&out).contains(container.to_str().unwrap()), "{case}");
            assert!(!said(&out).contains(support::REMOVES_A_FOLDER), "{case}");
            if seam == PLACING {
                assert_eq!(gone.state(), "restoring", "{case}");
                assert!(said(&out).contains("--abandon"), "{case}");
                let again = gone.restore(&["--yes"]);
                assert_eq!(again.code, 1, "{case}: {}", said(&again));
                let out = gone.restore(&["--abandon"]);
                assert_eq!(out.code, 0, "{case}: {}", said(&out));
                assert!(said(&out).contains(container.to_str().unwrap()), "{case}");
                assert!(!said(&out).contains(support::REMOVES_A_FOLDER), "{case}");
            } else if with_git {
                assert_eq!(gone.registered(), "", "{case}");
            }
            assert!(!gone.tree.exists(), "{case}");
            assert_eq!(
                support::snapshot_skipping(&container.join("tree"), &[], &[]),
                tree,
                "{case}"
            );
            gone.comes_back_elsewhere(&case);
        }
    }
}

// ---- the commands that are printed ----------------------------------------

/// The commands of ckpt's between backticks in `text`.
#[cfg(unix)]
fn commands(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find('`') {
        let fence = rest[at..].chars().take_while(|c| *c == '`').count();
        let body = &rest[at + fence..];
        let Some(end) = body.find(&"`".repeat(fence)) else {
            break;
        };
        if body[..end].starts_with("ckpt ") {
            found.push(body[..end].to_string());
        }
        rest = &body[end + fence..];
    }
    found
}

/// The commands that a stopped restore prints reach this workspace, whatever it
/// is called and whoever has its old name by now: run by a shell, as pasted.
#[cfg(unix)]
#[test]
fn the_commands_of_a_stopped_restore_can_be_pasted() {
    for (name, end) in [
        (None, "--yes"),
        (Some("it's `two` words"), "--yes"),
        (Some("it's `two` words"), "--abandon"),
    ] {
        let gone = Parked::new("faults-named", true);
        let mut asked = args(&gone).to_vec();
        if let Some(name) = name {
            // Somebody else is called `alpha` by now.
            let other = gone.sb.ws_dir().join("alpha");
            write(&other, "theirs.txt", "theirs\n");
            gone.sb.adopt(&other);
            asked.extend(["--name", name]);
        }
        let held = Paused::start(&gone.sb, PLACING, &asked);
        write(&gone.tree, "mine.txt", "the owner's\n");
        let out = held.release();
        let case = format!("{name:?}, {end}: {}", said(&out));
        assert_eq!(refused_code(&out), "ws/restore-placing-blocked", "{case}");
        let mine = gone.tree.join("mine.txt");
        std::fs::rename(mine, gone.sb.0.join("mine.txt")).unwrap();
        std::fs::remove_dir(&gone.tree).unwrap();
        // Those of the error, not the one of the plan.
        let found = commands(&out.stderr);
        let shell = found.iter().find(|c| c.contains(end));
        let shell = shell.unwrap_or_else(|| panic!("{case}: {found:?}"));
        let bin = std::path::Path::new(env!("CARGO_BIN_EXE_ckpt"));
        let path = format!(
            "{}:{}",
            bin.parent().unwrap().display(),
            std::env::var("PATH").unwrap()
        );
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", shell])
            .current_dir(gone.sb.project())
            .env("PATH", path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{case}: {shell}: {out:?}");
        if end == "--yes" {
            gone.is_back_at(&gone.tree, &case);
        } else {
            assert_eq!(gone.state(), "reclaimed", "{case}");
            gone.is_whole(&gone.tree, &case);
        }
    }
}

/// A command that deletes is told with a look before it, for every container
/// that is left, and with what is not looked for.
#[test]
fn every_leftover_is_told_with_a_look_first() {
    let gone = Parked::new("faults-leftovers", false);
    gone.killed(&[], "staged-recorded-unplaced");
    let one = gone.container();
    gone.killed(&[], "staged-recorded-unplaced");
    let two = gone.container();
    assert_ne!(one, two);
    let told = |what: &str, out: &ws_sandbox::Out| {
        for container in [&one, &two] {
            let shown = container.to_str().unwrap();
            let line = out.stdout.lines().find(|l| {
                l.contains(shown) && l.contains("look") && l.contains(support::REMOVES_A_FOLDER)
            });
            let line = line.unwrap_or_else(|| panic!("{what}, {shown}: {}", said(out)));
            let (look, command) = (line.find("look"), line.find(support::REMOVES_A_FOLDER));
            assert!(look < command, "{what}: {line}");
            assert!(line.contains("`tree`"), "{what}: {line}");
            let removed = line.matches(shown).count();
            assert!(removed >= 2, "{what}: named and in its command: {line}");
        }
    };
    told("the plan", &gone.restore(&["--dry-run"]));
    let out = gone.restore(&["--yes"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    let report = out.stdout.rsplit("restored ").next().unwrap().to_string();
    told(
        "the report",
        &ws_sandbox::Out {
            stdout: report,
            ..out
        },
    );
}

// ---- 8. the folder is asked for before anything is made in it -------------

#[test]
fn no_container_is_made_behind_a_link() {
    for with_git in [true, false] {
        let gone = Parked::new("faults-behind", with_git);
        let held = Paused::start_and_crash(
            &gone.sb,
            INTENT,
            "ws-restore:files-written-unverified",
            &args(&gone),
        );
        let away = gone.parent().with_file_name("away");
        support::rename_soon(gone.parent(), &away);
        link_dir(&away, gone.parent());
        let out = held.release();
        assert_eq!(
            refused_code(&out),
            "ws/restore-parent-moved",
            "{}",
            said(&out)
        );
        assert_eq!(names(&away), Vec::<String>::new());
        assert_eq!(gone.state(), "reclaimed");
        unlink_dir(gone.parent());
        support::rename_soon(&away, gone.parent());
        let out = gone.restore(&["--yes"]);
        assert_eq!(out.code, 0, "{}", said(&out));
    }
}

// ---- 11. files that are placed need nothing of Git ------------------------

/// The run that placed the files asked Git nothing. The one that finishes it
/// does not either, whatever became of the repository.
#[test]
fn placed_files_are_finished_without_asking_git() {
    let broken = ["a conditional include", "no objects", "no repository"];
    for what in broken {
        let gone = Parked::new("faults-files-only", true);
        gone.killed(&["--files-only"], "placed-record-unfinished");
        let repo = gone.repo.clone().unwrap();
        match what {
            "a conditional include" => {
                git(&repo, &["config", "includeIf.gitdir:/x/.path", "/nowhere"]);
            }
            "no objects" => {
                let objects = repo.join(".git/objects");
                support::rename_soon(&objects, &objects.with_file_name("objects-moved"));
            }
            _ => support::rename_soon(&repo, &repo.with_file_name("main-moved")),
        }
        let out = gone.restore(&["--yes", "--json"]);
        assert_eq!(out.code, 0, "{what}: {}", said(&out));
        assert_eq!(text(&json(&out), &["git", "kind"]), "files_only", "{what}");
        gone.is_back_at(&gone.tree, what);
    }
}

// ---- 13. the plan says what is there --------------------------------------

#[test]
fn a_refused_plan_says_what_is_at_the_target() {
    let gone = Parked::new("faults-taken", false);
    let line = |what: &str| {
        let out = gone.restore(&["--dry-run"]);
        let to = out.stdout.lines().find(|l| l.starts_with("  to "));
        let to = to.unwrap_or_default().to_string();
        assert!(!to.contains("will be"), "{what}: {to}");
        assert!(to.contains(gone.tree.to_str().unwrap()), "{what}: {to}");
        let doc = json(&gone.restore(&["--dry-run", "--json"]));
        assert_eq!(text(&doc, &["target_state"]), "taken", "{what}");
        assert_eq!(text(&doc, &["verdict"]), "refused", "{what}");
        assert!(to.contains("taken"), "{what}: {to}");
    };
    write(&gone.tree, "mine.txt", "the owner's\n");
    line("a full folder");
    std::fs::remove_dir_all(&gone.tree).unwrap();
    std::fs::write(&gone.tree, "a file\n").unwrap();
    line("a file");
    std::fs::remove_file(&gone.tree).unwrap();
    link_dir(&gone.sb.ws_dir(), &gone.tree);
    line("a link");
    unlink_dir(&gone.tree);
    if cfg!(windows) {
        std::fs::create_dir(&gone.tree).unwrap();
        line("an empty folder");
    }
    // Refused for another reason: nothing is promised either.
    let there = gone.sb.store().join("x");
    let out = gone.restore(&["--to", there.to_str().unwrap(), "--dry-run"]);
    assert!(out.stdout.contains("(does not exist)"), "{}", out.stdout);
}

// ---- 14. what the record says of a tree that a restore wrote --------------

/// `ws new` did not flush its tree; the restore that brings the workspace back
/// writes another one and flushes it, so no restart since can have torn it.
#[test]
fn a_restored_tree_is_not_called_torn_for_what_ws_new_did() {
    for killed in [
        None,
        Some("staged-recorded-unplaced"),
        Some("renamed-unrecorded"),
    ] {
        let gone = Parked::made_by_ws_new("faults-torn");
        let boot = |id: &str, args: &[&str]| {
            let mut command = support::ckpt_command(&gone.sb, args);
            command.env("CHECKPOINT_ALLOW_CRASH_POINTS", "1");
            command.env("CHECKPOINT_TEST_BOOT_ID", id);
            let out = command.output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        if let Some(seam) = killed {
            gone.killed(&[], seam);
        }
        boot("boot-1", &args(&gone));
        for id in ["boot-1", "boot-2"] {
            let listed = boot(id, &["ws", "list"]);
            assert!(!listed.contains("TORN"), "{killed:?}, {id}: {listed}");
        }
        let record = gone.sb.record(&gone.id);
        assert_eq!(
            get(&record, &["create", "tree_synced"]),
            &JsonValue::Bool(true),
            "{killed:?}"
        );
        // Only `ws verify` says this, and it did not look.
        let create = get(&record, &["create"]).as_object().unwrap();
        let verified = create.get("tree_verified_at");
        assert!(
            verified.is_none_or(|at| at.as_str().is_none()),
            "{create:?}"
        );
    }
}
