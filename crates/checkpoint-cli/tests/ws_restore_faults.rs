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

#[cfg(unix)]
use std::path::Path;

use parked::{said, Parked};
#[cfg(unix)]
use support::staging_in;
use support::{names, refused_code, Paused};
use ws_sandbox::{get, git, json, link_dir, text, unlink_dir, write};

const INTENT: &str = "ws-restore:intent-recorded-before-staging";
const STAGED: &str = "ws-restore:staged-before-rename";
const PREPARED: &str = "ws-restore:prepared-before-publication";
const PLACING: &str = "ws-restore:placing-before-rename";

/// Every seam at which the tree of an attached restore is not placed yet.
const UNPLACED: [&str; 6] = [
    "intent-recorded-nothing-staged",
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

/// Git knows of the registration of a stopped restore by one path. Another
/// `--to` is refused before the record is changed, and the restore goes on where
/// it began.
#[test]
fn a_registration_under_way_is_not_sent_somewhere_else() {
    for seam in ["registering-recorded", "published", "placing-recorded"] {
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
            std::fs::rename(gone.parent(), away).unwrap();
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

/// A folder above a container that nobody can look into for now: the container
/// stays in the record, and is named again once it can be seen.
#[cfg(unix)]
#[test]
fn a_container_that_cannot_be_looked_at_is_not_forgotten() {
    use ws_sandbox::set_mode;
    if checkpoint_fs::account::effective_uid() == Some(0) {
        eprintln!("SKIP: root reads every folder");
        return;
    }
    struct Open<'a>(&'a Path);
    impl Drop for Open<'_> {
        fn drop(&mut self) {
            set_mode(self.0, 0o755);
        }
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
        set_mode(&hidden, 0o000);
        let open = Open(&hidden);
        let out = gone.restore(&["--abandon"]);
        let case = format!("git {with_git}: {}", said(&out));
        assert_eq!(out.code, 0, "{case}");
        assert!(out.stdout.contains(shown), "{case}");
        assert!(!said(&out).contains(support::REMOVES_A_FOLDER), "{case}");
        let plan = gone.restore(&["--files-only", "--dry-run"]);
        assert!(plan.stdout.contains(shown), "hidden: {}", said(&plan));
        drop(open);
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
    ws_sandbox::set_mode(&container, 0o500);
    let out = gone.restore(&["--abandon"]);
    ws_sandbox::set_mode(&container, 0o700);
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
            ws_sandbox::set_mode(&gone.tree, 0o000);
            let out = gone.restore(&[end]);
            ws_sandbox::set_mode(&gone.tree, 0o755);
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
        std::fs::rename(gone.parent(), &away).unwrap();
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
        std::fs::rename(&away, gone.parent()).unwrap();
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
                std::fs::rename(&objects, objects.with_file_name("objects-moved")).unwrap();
            }
            _ => std::fs::rename(&repo, repo.with_file_name("main-moved")).unwrap(),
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
            &checkpoint_format::JsonValue::Bool(true),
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
