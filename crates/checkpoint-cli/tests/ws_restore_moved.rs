//! A restore whose surroundings change while it runs or after it was stopped:
//! the folder above is moved and a link put in its place, the repository is
//! moved, the branch goes on, Git can no longer be attached, or can again.
//! (docs/HAZARDS.md H193)
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/ws_restore_parked.rs"]
mod parked;
#[path = "cli/ws_restore_support.rs"]
mod support;
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::path::PathBuf;

use parked::{said, Parked};
use support::{refused_code, staging_in, Paused, REMOVES_A_FOLDER};
use ws_sandbox::{get, git, json, link_dir, text, unlink_dir, write};

const INTENT: &str = "ws-restore:intent-recorded-before-staging";
const STAGED: &str = "ws-restore:staged-before-rename";
const PREPARED: &str = "ws-restore:prepared-before-publication";
const PLACING: &str = "ws-restore:placing-before-rename";

/// Move the folder above the tree away and put a link to it in its place.
/// `None`: Windows does not move it, because a program has something in it open.
fn linked_away(gone: &Parked) -> Option<PathBuf> {
    let away = gone.parent().with_file_name("away");
    if let Err(err) = std::fs::rename(gone.parent(), &away) {
        let held = cfg!(windows) && err.kind() == std::io::ErrorKind::PermissionDenied;
        assert!(held, "{err}");
        return None;
    }
    link_dir(&away, gone.parent());
    Some(away)
}

/// [`linked_away`] where no program of this suite has anything open: a scanner
/// can have, for a moment (Windows).
fn linked_away_soon(gone: &Parked) -> PathBuf {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        if let Some(away) = linked_away(gone) {
            return away;
        }
        assert!(
            std::time::Instant::now() < until,
            "something keeps {} open",
            gone.parent().display()
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn put_back(gone: &Parked) {
    unlink_dir(gone.parent());
    let away = gone.parent().with_file_name("away");
    std::fs::rename(away, gone.parent()).unwrap();
}

/// On every way to the placement the folder is asked for again: a worktree is
/// never registered by the path of a link, and no tree is put behind one.
#[test]
fn a_link_in_the_place_of_the_folder_above_is_not_registered() {
    // (where the run before was killed, where this one waits)
    for (killed, seam) in [
        (None, INTENT),
        (None, STAGED),
        (None, PREPARED),
        (None, PLACING),
        (Some("registering-recorded"), INTENT),
        (Some("published"), INTENT),
        (Some("placing-recorded"), INTENT),
        (Some("placing-recorded"), PLACING),
    ] {
        for with_git in [true, false] {
            if !with_git && (killed.is_some() || [PREPARED, PLACING].contains(&seam)) {
                continue;
            }
            let case = format!("{killed:?}, {seam}, git {with_git}");
            let gone = Parked::new("moved-parent", with_git);
            if let Some(killed) = killed {
                gone.killed(&[], killed);
            }
            let held = Paused::start(&gone.sb, seam, &["ws", "restore", &gone.id, "--yes"]);
            let away = linked_away(&gone);
            let out = held.release();
            let case = format!("{case}: {}", said(&out));
            let Some(away) = away else {
                // This run itself has the tree in it open.
                eprintln!("NOT-MOVED {seam}");
                assert_ne!(seam, INTENT, "{case}");
                assert_eq!(out.code, 0, "{case}");
                gone.is_back_at(&gone.tree, &case);
                continue;
            };
            assert_eq!(refused_code(&out), "ws/restore-parent-moved", "{case}");
            assert!(!away.join("alpha").exists(), "{case}");
            let begun = killed.is_some() || seam == PLACING;
            if begun {
                assert_eq!(gone.state(), "restoring", "{case}");
            } else {
                // Nothing of it is left, and the next run starts anew.
                assert_eq!(gone.state(), "reclaimed", "{case}");
                assert_eq!(staging_in(&away), Vec::<String>::new(), "{case}");
                if with_git {
                    assert_eq!(gone.registered(), "", "{case}");
                }
            }
            put_back(&gone);
            let out = gone.restore(&["--yes"]);
            assert_eq!(out.code, 0, "{case}: {}", said(&out));
            gone.is_back_at(&gone.tree, &case);
            if with_git {
                let trees = gone.registered();
                assert_eq!(trees.matches("worktree ").count(), 1, "{case}: {trees}");
                assert!(!trees.contains("locked"), "{case}: {trees}");
            }
        }
    }
}

/// `--abandon` finishes a placement that began only while the folder is the
/// same: else the files stay where they are, and it says where.
#[test]
fn abandon_puts_no_tree_behind_a_link() {
    let gone = Parked::new("moved-abandon", true);
    gone.killed(&[], "placing-recorded");
    let container = gone.container();
    let away = linked_away_soon(&gone);
    let out = gone.restore(&["--abandon", "--json"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    assert!(!away.join("alpha").exists());
    let doc = json(&out);
    let notes = format!("{:?}", get(&doc, &["notes"]));
    assert!(notes.contains("kept in"), "{notes}");
    let kept = get(&doc, &["kept"]).as_array().unwrap();
    assert_eq!(kept.len(), 1, "{doc:?}");
    assert_eq!(kept[0].as_str(), container.to_str());
    assert!(get(&doc, &["leftovers"]).as_array().unwrap().is_empty());
    gone.is_whole(&container.join("tree"), "kept");
    put_back(&gone);
    gone.comes_back_elsewhere("abandoned behind a link");
    gone.is_whole(&container.join("tree"), "still kept");
}

/// What `--abandon` did and what it left is told, not only recorded.
#[test]
fn abandon_says_what_it_did() {
    let gone = Parked::new("moved-said", true);
    gone.killed(&[], "placing-recorded");
    let out = gone.restore(&["--abandon"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    gone.is_whole(&gone.tree, "finished");
    for what in ["was finished: the files are at", "left it registered"] {
        assert!(out.stdout.contains(what), "{what}: {}", out.stdout);
    }
    assert!(out.stdout.contains(gone.tree.to_str().unwrap()));
    let record = gone.sb.record(&gone.id);
    let note = text(&record, &["restore", "note"]);
    assert!(note.contains("left it registered"), "{note}");
}

/// The branch got another commit after the index was built: a worktree of it
/// would show what the commit brought as edits. It is not registered, and the
/// next run restores the files alone.
#[test]
fn a_branch_that_moved_before_the_registration() {
    let gone = Parked::new("moved-branch", true);
    let repo = gone.repo.clone().unwrap();
    let held = Paused::start(&gone.sb, PREPARED, &["ws", "restore", &gone.id, "--yes"]);
    let newer = git(
        &repo,
        &[
            "commit-tree",
            "-p",
            "feature",
            "-m",
            "newer",
            "feature^{tree}",
        ],
    );
    git(&repo, &["update-ref", "refs/heads/feature", newer.trim()]);
    let out = held.release();
    assert_eq!(
        refused_code(&out),
        "ws/restore-branch-moved",
        "{}",
        said(&out)
    );
    assert_eq!(gone.state(), "reclaimed");
    assert_eq!(gone.registered(), "");
    let out = gone.restore(&["--yes", "--json"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    assert_eq!(text(&json(&out), &["git", "kind"]), "files_only");
    gone.is_back_at(&gone.tree, "files only");
}

/// A run that had begun a registration, and one after it that restores the
/// files alone and is stopped too: the third finishes it.
#[test]
fn a_registration_that_was_begun_does_not_hold_up_the_files() {
    for seam in ["staged-recorded-unplaced", "placed-record-unfinished"] {
        let gone = Parked::new("moved-fallback", true);
        let repo = gone.repo.clone().unwrap();
        let args = ["ws", "restore", &gone.id, "--yes"];
        Paused::start(&gone.sb, PREPARED, &args).kill();
        assert_eq!(support::names(&repo.join(".git/ckpt-staging")).len(), 1);
        let other = gone.sb.ws_dir().join("theirs");
        let there = other.to_str().unwrap();
        git(&repo, &["worktree", "add", "-q", there, "feature"]);
        gone.killed(&[], seam);
        let record = gone.sb.record(&gone.id);
        let op = get(&record, &["restore"]).as_object().unwrap();
        let begun = op.get("register");
        assert!(begun.is_none_or(|r| r.as_object().is_none()), "{op:?}");
        let staging = repo.join(".git/ckpt-staging");
        assert_eq!(support::names(&staging), Vec::<String>::new(), "{seam}");
        // Also when Git could take the branch again by now.
        git(&repo, &["worktree", "remove", "--force", there]);
        let out = gone.restore(&["--yes"]);
        assert_eq!(out.code, 0, "{seam}: {}", said(&out));
        gone.is_back_at(&gone.tree, seam);
    }
}

/// `--files-only` is not repeated by whoever finishes the run: the files stand
/// there already, and are not taken for a registration that is gone.
#[test]
fn files_that_were_placed_without_git_are_finished_without_it() {
    let gone = Parked::new("moved-files-only", true);
    gone.killed(&["--files-only"], "placed-record-unfinished");
    let out = gone.restore(&["--yes", "--json"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    assert_eq!(text(&json(&out), &["git", "kind"]), "files_only");
    gone.is_back_at(&gone.tree, "finished");
    assert_eq!(gone.registered(), "");
}

/// A container in which a tree stood that was public is not named for removal
/// by `--abandon` either.
#[test]
fn abandon_names_no_command_for_a_tree_that_was_public() {
    let gone = Parked::new("moved-public", true);
    gone.killed(&[], "placing-recorded");
    let container = gone.container();
    write(&gone.tree, "mine.txt", "the owner's\n");
    let out = gone.restore(&["--abandon"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    assert!(!said(&out).contains(REMOVES_A_FOLDER), "{}", said(&out));
    assert!(
        out.stdout.contains(container.to_str().unwrap()),
        "{}",
        out.stdout
    );
    gone.is_whole(&container.join("tree"), "kept");
    assert_eq!(support::names(&gone.tree), ["mine.txt"]);
}

/// The repository went and a file has the name of its folder: nothing is
/// registered in it, and the restore is let go of.
#[test]
fn a_file_in_the_place_of_the_repository() {
    let gone = Parked::new("moved-repository", true);
    gone.killed(&[], "published");
    let repo = gone.repo.clone().unwrap();
    std::fs::rename(&repo, repo.with_file_name("main-moved")).unwrap();
    std::fs::write(&repo, "the owner's\n").unwrap();
    let out = gone.restore(&["--abandon"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    assert!(
        out.stdout.contains("is not there any more"),
        "{}",
        out.stdout
    );
    assert_eq!(std::fs::read(&repo).unwrap(), b"the owner's\n");
    gone.comes_back_elsewhere("a file for a repository");
}

/// The pause register law, for the part of the slice that this suite arms.
#[test]
fn the_pause_points_here_are_the_rest_of_the_slice() {
    let mine = &checkpoint_format::seam::WS_RESTORE_PAUSE_POINTS[2..];
    assert_eq!(mine, &[PREPARED, PLACING]);
    for point in mine {
        assert!(checkpoint_format::seam::PAUSE_POINTS.contains(point));
    }
}
