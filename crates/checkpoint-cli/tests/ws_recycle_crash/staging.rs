//! What is in the hidden staging folder of a recycle that stopped (HAZARDS
//! H201): ckpt's own files there are used and removed, and nothing else is, in
//! whatever phase the run stopped.

use std::path::PathBuf;

use support::Out;

use super::*;

const INTENT: &str = "ws-recycle:staged-tree-untouched";
const CLEARING: &str = "ws-recycle:clearing-recorded";
const PLACING: &str = "ws-recycle:cleared-unplaced";
const ATTACHING: &str = "ws-recycle:placed-git-unswitched";

const MINE: &str = "the owner's own\n";

fn staging_of(w: &World) -> Option<PathBuf> {
    let parent = w.ws("agent-1").parent().unwrap().to_path_buf();
    let mut names = support::names(&parent).into_iter();
    let name = names.find(|name| name.starts_with(".ckpt-recycle-"))?;
    Some(parent.join(name))
}

/// Where the record has it, there or not.
fn staging_in_the_record(w: &World) -> PathBuf {
    let records = w.records();
    let new = records.iter().find(|r| text(r, &["name"]) == "agent-2");
    PathBuf::from(text(new.unwrap(), &["create", "staging"]))
}

/// A recycle that was killed at `seam`, and its staging folder.
fn stopped(tag: &str, seam: &str) -> (World, String, PathBuf) {
    let (w, _, c2) = setup(tag);
    kill(&w, seam, &c2);
    let staging = staging_of(&w).expect("the staging folder");
    (w, c2, staging)
}

fn go_on(w: &World) -> Out {
    ck(w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"])
}

fn give_up(w: &World) -> Out {
    ck(w, &["ws", "new", "agent-2", "--abandon"])
}

fn said(out: &Out) -> String {
    format!("{}{}", out.stdout, out.stderr)
}

fn assert_finished(w: &World, out: &Out, commit: &str, tag: &str) {
    assert_eq!(out.code, 0, "{tag}: {}", said(out));
    assert_exact(w, &w.ws("agent-2"), commit, tag);
}

/// The staging folder is named, and no command that removes it is given.
fn assert_kept(out: &Out, staging: &Path, tag: &str) {
    let said = said(out);
    assert!(said.contains(staging.to_str().unwrap()), "{tag}: {said}");
    for removal in ["rm -rf", "Remove-Item"] {
        let offered = said
            .lines()
            .any(|line| line.contains(removal) && line.contains(".ckpt-recycle-"));
        assert!(!offered, "{tag}: {said}");
    }
}

/// The names of a commit are in the order of their UTF-16 units, which is not
/// that of their bytes: the folder is ckpt's whatever the files are called.
#[test]
fn what_ckpt_staged_is_its_own_whatever_it_is_called() {
    if !sudo_ok("what_ckpt_staged_is_its_own_whatever_it_is_called") {
        return;
    }
    for next in ["--continue", "--abandon"] {
        let (w, _, _) = setup("staging-names");
        let proj = w.proj();
        for name in ["\u{1f600}", "\u{ff41}", "z"] {
            write(&proj, &format!("{name}.txt"), "a file\n");
            write(&proj, &format!("{name}/in.txt"), "in a folder\n");
        }
        w.git(&proj, &["add", "-A"]);
        w.git(&proj, &["commit", "-q", "-m", "c3"]);
        let c3 = rev(&w, "HEAD");
        kill(&w, CLEARING, &c3);
        let out = match next {
            "--continue" => go_on(&w),
            _ => give_up(&w),
        };
        assert_eq!(out.code, 0, "{next}: {}", said(&out));
        assert_eq!(staging_of(&w), None, "{next}: {}", said(&out));
        if next == "--continue" {
            assert_exact(&w, &w.ws("agent-2"), &c3, next);
        }
    }
}

/// A staged file that is a file outside too: it is not placed, nor is anything
/// of it changed.
#[test]
fn a_staged_file_with_another_name_is_not_placed_nor_touched() {
    if !sudo_ok("a_staged_file_with_another_name_is_not_placed_nor_touched") {
        return;
    }
    for same in [true, false] {
        let (w, c2, staging) = stopped("staging-linked", PLACING);
        let (staged, outside) = (staging.join("files/gen/g05.txt"), w.base.join("outside"));
        if same {
            fs::hard_link(&staged, &outside).unwrap();
        } else {
            fs::write(&outside, MINE).unwrap();
            fs::remove_file(&staged).unwrap();
            fs::hard_link(&outside, &staged).unwrap();
        }
        let before = (identity(&outside), fs::read(&outside).unwrap());
        std::thread::sleep(std::time::Duration::from_millis(50));
        write(&w.ws("agent-1"), "target/debug/later", "built since\n");
        let out = go_on(&w);
        assert_finished(&w, &out, &c2, "linked");
        let placed = w.ws("agent-2").join("gen/g05.txt");
        assert_ne!(identity(&placed).0, before.0 .0, "{same}: it was placed");
        assert_eq!(
            before,
            (identity(&outside), fs::read(&outside).unwrap()),
            "{same}"
        );
        assert_eq!(identity(&staged).0, before.0 .0, "{same}");
        assert_kept(&out, &staging, "linked");
    }
}

/// Files of somebody's that could pass for ckpt's by their place: where the new
/// commit has a file that ckpt did not stage, as it stays in the tree, and in a
/// folder that ckpt makes only later.
#[test]
fn files_at_places_that_ckpt_did_not_write_are_kept() {
    if !sudo_ok("files_at_places_that_ckpt_did_not_write_are_kept") {
        return;
    }
    for seam in [INTENT, CLEARING] {
        for (place, body) in [
            ("files/keep/k05.txt", MINE),
            ("files/keep/k05.txt", "kept 5\n"),
            ("refill-mine/gen/g01.txt", "generated 1\n"),
            ("refill-01234567/gen/g01.txt", "generated 1\n"),
            ("mine.md", MINE),
        ] {
            for run in [go_on, give_up] {
                let (w, _, staging) = stopped("staging-places", seam);
                write(&staging, place, body);
                let out = run(&w);
                let tag = format!("{seam} {place}");
                let there = fs::read_to_string(staging.join(place));
                assert_eq!(there.ok().as_deref(), Some(body), "{tag}: {}", said(&out));
                assert!(staging.join("files/gen/g05.txt").exists(), "{tag}");
                assert_kept(&out, &staging, &tag);
                if out.code != 0 {
                    assert_eq!(out.code_word(), "ws/recycle-staging-changed", "{tag}");
                    // And there is a way out, which keeps it as well.
                    if state_of(&w, "agent-2") == "creating" {
                        let out = give_up(&w);
                        assert_eq!(out.code, 0, "{tag}: {}", said(&out));
                    }
                    assert!(staging.join(place).exists(), "{tag}");
                }
                assert_eq!(state_of(&w, "agent-2"), "absent", "{tag}");
            }
        }
    }
}

/// Once the tree was cleared the run can finish past what somebody put there:
/// it does, and what they put there stays, an empty folder too.
#[test]
fn what_does_not_stand_in_the_way_is_kept_and_the_recycle_finishes() {
    if !sudo_ok("what_does_not_stand_in_the_way_is_kept_and_the_recycle_finishes") {
        return;
    }
    for seam in [PLACING, "ws-recycle:mid-place"] {
        for place in [
            "mine.md",
            "my folder/",
            "files/my folder/",
            "files/gen/mine/",
        ] {
            let (w, c2, staging) = stopped("staging-finishes", seam);
            let at = staging.join(place);
            if place.ends_with('/') {
                fs::create_dir_all(&at).unwrap();
            } else {
                fs::write(&at, MINE).unwrap();
            }
            let out = go_on(&w);
            let tag = format!("{seam} {place}");
            assert_finished(&w, &out, &c2, &tag);
            assert!(at.exists(), "{tag}: {}", said(&out));
            assert_kept(&out, &staging, &tag);
            assert!(!staging.join("files/gen/g05.txt").exists(), "{tag}");
        }
    }
    // All was placed and the folder is gone: one that comes to be there is not
    // ckpt's.
    let (w, _, c2) = setup("staging-gone");
    kill(&w, ATTACHING, &c2);
    let at = staging_in_the_record(&w);
    assert!(!at.exists());
    write(&at, "bin/run.sh", MINE);
    let out = go_on(&w);
    assert_finished(&w, &out, &c2, ATTACHING);
    assert_eq!(fs::read_to_string(at.join("bin/run.sh")).unwrap(), MINE);
    assert_kept(&out, &at, ATTACHING);
}

/// An edit of a staged file is somebody's work. Before the tree is cleared the
/// files would be written again over it, so the run stops. Later the commit's
/// file comes from the store, and the edited one stays where it is.
#[test]
fn an_edit_of_a_staged_file_is_kept() {
    if !sudo_ok("an_edit_of_a_staged_file_is_kept") {
        return;
    }
    for seam in [INTENT, CLEARING, PLACING] {
        for body in [MINE, "mine\n", "generated 5\nand more\n"] {
            for run in [go_on, give_up] {
                let (w, c2, staging) = stopped("staging-edited", seam);
                let edited = staging.join("files/gen/g05.txt");
                fs::write(&edited, body).unwrap();
                let out = run(&w);
                let there = fs::read_to_string(&edited);
                assert_eq!(there.ok().as_deref(), Some(body), "{seam}: {}", said(&out));
                assert_kept(&out, &staging, seam);
                if state_of(&w, "agent-2") == "ready" {
                    assert_finished(&w, &out, &c2, seam);
                } else if out.code != 0 {
                    assert_eq!(out.code_word(), "ws/recycle-staging-changed", "{seam}");
                }
            }
        }
    }
}

/// What was staged and what the tree needs now can differ: the owner gives a file
/// the commit's content meanwhile, so it stays. The copy of it is still ckpt's.
#[test]
fn a_file_that_need_not_be_staged_any_more_was_still_staged_by_ckpt() {
    if !sudo_ok("a_file_that_need_not_be_staged_any_more_was_still_staged_by_ckpt") {
        return;
    }
    for seam in [INTENT, CLEARING] {
        let (w, c2, staging) = stopped("staging-needless", seam);
        assert!(staging.join("files/keep/k03.txt").exists());
        write(&w.ws("agent-1"), "keep/k03.txt", "kept 3\n");
        let out = go_on(&w);
        assert_finished(&w, &out, &c2, seam);
        assert_eq!(staging_of(&w), None, "{seam}: {}", said(&out));
    }
}

/// What a power loss leaves of a staged file holds nothing of anybody's: the
/// beginning of it, or zeros.
#[test]
fn a_staged_file_cut_short_is_written_again() {
    if !sudo_ok("a_staged_file_cut_short_is_written_again") {
        return;
    }
    for seam in [INTENT, CLEARING, PLACING] {
        for body in [&b""[..], b"gener", b"gen\0\0\0\0\0\0\0\0\0"] {
            for run in [go_on, give_up] {
                let (w, c2, staging) = stopped("staging-torn", seam);
                fs::write(staging.join("files/gen/g05.txt"), body).unwrap();
                let out = run(&w);
                assert_eq!(out.code, 0, "{seam}: {}", said(&out));
                if state_of(&w, "agent-2") == "ready" {
                    assert_finished(&w, &out, &c2, seam);
                }
                // (Past the clearing `--abandon` names it and removes nothing.)
                let gone = staging_of(&w).is_none();
                assert!(gone || seam == PLACING, "{seam}: {}", said(&out));
            }
        }
    }
}

/// A folder that others can write in need not hold what ckpt put there.
#[cfg(unix)]
#[test]
fn a_staging_folder_that_others_can_write_in_is_not_used_or_removed() {
    use std::os::unix::fs::PermissionsExt;
    if !sudo_ok("a_staging_folder_that_others_can_write_in_is_not_used_or_removed") {
        return;
    }
    for seam in [INTENT, CLEARING, PLACING] {
        for run in [go_on, give_up] {
            let (w, _, staging) = stopped("staging-shared", seam);
            let before = snapshot(&staging);
            fs::set_permissions(&staging, fs::Permissions::from_mode(0o777)).unwrap();
            let out = run(&w);
            assert!(snapshot(&staging) == before, "{seam}: {}", said(&out));
            assert_kept(&out, &staging, seam);
            assert_ne!(state_of(&w, "agent-2"), "ready", "{seam}");
            if out.code != 0 && state_of(&w, "agent-2") == "creating" {
                let out = give_up(&w);
                assert_eq!(out.code, 0, "{seam}: {}", said(&out));
                assert!(snapshot(&staging) == before, "{seam}: {}", said(&out));
            }
        }
    }
}

/// A run that stopped before it changed anything is undone by the `--continue`
/// that meets somebody's file: it says so once, and tells no command that the
/// undoing has made useless.
#[test]
fn an_undone_recycle_is_not_told_to_go_on() {
    if !sudo_ok("an_undone_recycle_is_not_told_to_go_on") {
        return;
    }
    let (w, _, staging) = stopped("staging-undone", INTENT);
    fs::write(staging.join("mine.md"), MINE).unwrap();
    let out = go_on(&w);
    let said = said(&out);
    assert_eq!(out.code_word(), "ws/recycle-staging-changed", "{said}");
    for dead in ["--continue", "--abandon"] {
        assert!(!said.contains(dead), "{said}");
    }
    assert_eq!(said.matches("mine.md").count(), 1, "{said}");
    assert_eq!(state_of(&w, "agent-1"), "ready");
    // The same for what Git says there.
    let (w, c2, _) = stopped("git-undone", INTENT);
    let tree = w.ws("agent-1");
    w.git(&tree, &["checkout", "-q", "--detach", &c2]);
    let out = go_on(&w);
    let said = self::said(&out);
    assert_ne!(out.code, 0, "{said}");
    assert_eq!(state_of(&w, "agent-1"), "ready", "{said}");
    for dead in ["--continue", "--abandon"] {
        assert!(!said.contains(dead), "{said}");
    }
}

/// `--abandon` was stopped itself, after the old record and before the new one:
/// the next one finishes it, and tells what there is.
#[test]
fn an_abandon_that_stopped_is_finished_by_the_next() {
    if !sudo_ok("an_abandon_that_stopped_is_finished_by_the_next") {
        return;
    }
    for next in ["--abandon", "--continue"] {
        let (w, _, _) = stopped("abandon-twice", "ws-recycle:mid-clear");
        let tree = w.ws("agent-1");
        let new = w
            .records()
            .iter()
            .find(|record| text(record, &["name"]) == "agent-2")
            .map(|record| text(record, &["workspace_id"]).to_string())
            .unwrap();
        let record = w.store().join(format!("workspaces/{new}.json"));
        let unfinished = fs::read(&record).unwrap();
        let first = give_up(&w);
        assert_eq!(first.code, 0, "{}", said(&first));
        // As that stop leaves it.
        fs::write(&record, unfinished).unwrap();
        let at = tree.to_str().unwrap();
        w.git(&w.proj(), &["worktree", "unlock", at]);
        let out = ck(&w, &["ws", "new", "agent-2", next, "--json"]);
        assert_eq!(out.code, 0, "{next}: {}", said(&out));
        assert!(
            !out.stdout.contains("never began"),
            "{next}: {}",
            out.stdout
        );
        let doc = out.json();
        let rescue = support::get(&doc, &["rescue_checkpoints"]);
        assert!(
            !rescue.as_array().unwrap().is_empty(),
            "{next}: {}",
            out.stdout
        );
        assert_eq!(text(&doc, &["recycled_from", "state"]), "recycled");
        assert!(out.stdout.contains("ws restore"), "{next}: {}", out.stdout);
        let listed = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
        assert!(listed.contains("locked ckpt:"), "{next}: {listed}");
        assert_eq!(state_of(&w, "agent-2"), "absent");
        assert_rescued(&w, next);
    }
}

/// A file that the tree had as the commit has it is written anew all the same
/// when it has another name outside (W59). Its staged copy, and the folder it
/// is in, are ckpt's whatever happens to that name: placed, or gone meanwhile.
#[test]
fn a_file_written_anew_for_its_other_name_was_staged_by_ckpt() {
    if !sudo_ok("a_file_written_anew_for_its_other_name_was_staged_by_ckpt") {
        return;
    }
    let linked = |tag: &str| {
        let (w, _, c2) = setup(tag);
        let tree = w.ws("agent-1");
        // Nothing else in `keep` is the commit's to write.
        write(&tree, "keep/k03.txt", "kept 3\n");
        let outside = w.base.join("outside");
        fs::hard_link(tree.join("keep/k05.txt"), &outside).unwrap();
        (w, c2, outside)
    };
    // Without a stop.
    let (w, c2, _) = linked("anew-whole");
    let args = [
        "ws",
        "new",
        "agent-2",
        "--recycle-from",
        "agent-1",
        "--sudo-scan",
        "--rev",
        &c2,
    ];
    let out = ck(&w, &args);
    assert_finished(&w, &out, &c2, "whole");
    assert_eq!(staging_of(&w), None, "whole: {}", said(&out));
    assert!(!said(&out).contains("did not put there"), "{}", said(&out));
    // Placed again from where the stop left it torn.
    let (w, c2, _) = linked("anew-torn");
    kill(&w, PLACING, &c2);
    let staging = staging_of(&w).unwrap();
    fs::write(staging.join("files/keep/k05.txt"), b"ke").unwrap();
    let out = go_on(&w);
    assert_finished(&w, &out, &c2, "torn");
    assert_eq!(staging_of(&w), None, "torn: {}", said(&out));
    // The other name went while it was stopped.
    for seam in [INTENT, CLEARING] {
        for run in [go_on, give_up] {
            let (w, c2, outside) = linked("anew-unlinked");
            kill(&w, seam, &c2);
            fs::remove_file(&outside).unwrap();
            let out = run(&w);
            assert_eq!(out.code, 0, "{seam}: {}", said(&out));
            assert_eq!(staging_of(&w), None, "{seam}: {}", said(&out));
            if state_of(&w, "agent-2") == "ready" {
                assert_finished(&w, &out, &c2, seam);
            }
        }
    }
}

/// A folder that cannot be looked into is somebody's: it stays, and so does
/// the staging folder, which no command is given to remove.
#[cfg(unix)]
#[test]
fn a_staged_folder_that_cannot_be_looked_into_is_kept() {
    use std::os::unix::fs::PermissionsExt;
    if !sudo_ok("a_staged_folder_that_cannot_be_looked_into_is_kept") {
        return;
    }
    let (w, c2, staging) = stopped("staging-closed", PLACING);
    let gen = staging.join("files/gen");
    for name in support::names(&gen) {
        fs::remove_file(gen.join(name)).unwrap();
    }
    fs::set_permissions(&gen, fs::Permissions::from_mode(0o000)).unwrap();
    let out = go_on(&w);
    let there = gen.is_dir();
    if there {
        fs::set_permissions(&gen, fs::Permissions::from_mode(0o700)).unwrap();
    }
    assert_finished(&w, &out, &c2, "closed");
    assert!(there, "{}", said(&out));
    assert_kept(&out, &staging, "closed");
}

/// A folder deep in the staging folder that others can get to and write in
/// need not hold what ckpt put there either.
#[cfg(unix)]
#[test]
fn a_staged_folder_that_others_can_write_in_is_not_used_or_removed() {
    use std::os::unix::fs::PermissionsExt;
    if !sudo_ok("a_staged_folder_that_others_can_write_in_is_not_used_or_removed") {
        return;
    }
    let mode = |at: &Path, mode| fs::set_permissions(at, fs::Permissions::from_mode(mode));
    let (w, c2, staging) = stopped("staging-shared-deep", PLACING);
    let gen = staging.join("files/gen");
    mode(&staging, 0o755).unwrap();
    mode(&staging.join("files"), 0o755).unwrap();
    mode(&gen, 0o777).unwrap();
    let before = snapshot(&gen);
    let out = go_on(&w);
    assert_finished(&w, &out, &c2, "shared");
    assert!(gen.is_dir() && snapshot(&gen) == before, "{}", said(&out));
    assert_kept(&out, &staging, "shared");
}
