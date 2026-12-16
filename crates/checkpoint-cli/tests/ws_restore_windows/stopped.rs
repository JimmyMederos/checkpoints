//! Killed at any step, the next command finishes the restore or undoes it, and
//! the commands that ckpt prints run as they are printed. A program in the way
//! stops it for a while at the most.

use std::time::{Duration, Instant};

use super::holder::{Break, Hold, Holder, Lease, GENERIC_READ};
use super::world::{READ_WRITE_SHARE, SHARE_ALL};
use super::*;

/// Every seam, and whether the tree stands at its target there.
const SEAMS: [(&str, bool); 12] = [
    ("intent-recorded-nothing-staged", false),
    ("registration-named-nothing-staged", false),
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
        "registration-named-nothing-staged"
        | "registering-recorded"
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
        let out = gone.paused_with(&[], STAGED, &SHORT_WAITS, || {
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
        assert!(took < Duration::from_secs(40), "{took:?}");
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

/// Programs that Windows asks to let go of a file, and that never answer, end
/// the restore when the time to wait is over, for the rename and then for the
/// removal. The record still goes back to `reclaimed`, also past a program that
/// has it open and answers after a while.
#[test]
fn programs_that_never_let_go() {
    let gone = plain("stopped-lease");
    let mut programs = Vec::new();
    let record = format!("{}.json", gone.w.id);
    let record = gone.sb().store().join("workspaces").join(record);
    let mut container = None;
    let started = Instant::now();
    let out = gone.paused_with(&[], STAGED, &SHORT_WAITS, || {
        let found = containers(gone.parent()).remove(0);
        for file in ["src/lib.rs", "docs/notes.md", ".ckptignore"] {
            let hold = Hold::Lease(Lease::ReadHandle, Break::Ignored);
            programs.push(Holder::new(hold, &found.join("tree").join(file)));
        }
        programs.push(Holder::new(
            Hold::Lease(Lease::Batch, Break::Closes(100)),
            &record,
        ));
        container = Some(found);
    });
    let took = started.elapsed();
    let (code, message) = refusal(&out);
    assert_eq!(code, "ws/restore-place-failed", "{message}");
    assert!(took > Duration::from_secs(1), "nobody was waited for");
    assert!(took < Duration::from_secs(40), "{took:?}");
    assert!(!gone.w.tree.exists());
    assert!(!message.contains("could not be put back"), "{message}");
    assert_eq!(gone.w.state(), "reclaimed", "{message}");
    for program in programs {
        program.release();
    }
    // What could not be removed is ckpt's own, and is told so.
    let container = container.unwrap();
    if container.exists() {
        assert!(message.contains("Remove-Item -Recurse"), "{message}");
    }
    let out = gone.restore(&["--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(work_in(&gone.w.tree), gone.work);
    assert_eq!(gone.w.state(), "ready");
}

/// The registration of another worktree is none of this restore's: a program
/// that never lets go of it takes none of the time to wait.
#[test]
fn a_program_that_holds_the_registration_of_another_worktree() {
    for (seam, flag) in [
        ("ws-restore:published", "--yes"),
        ("ws-restore:placed-recorded", "--yes"),
        ("ws-restore:registering-recorded", "--abandon"),
        ("ws-restore:published", "--abandon"),
        ("ws-restore:placing-recorded", "--abandon"),
    ] {
        let gone = linked("stopped-other-tree");
        let project = gone.sb().project();
        let other = gone.sb().ws_dir().join("other");
        let there = other.to_str().unwrap();
        git(&project, &["worktree", "add", "-q", "--detach", there]);
        git(&project, &["worktree", "lock", there]);
        gone.killed(&[], seam);
        let locked = project.join(".git/worktrees/other/locked");
        let program = Holder::new(Hold::Lease(Lease::Batch, Break::Ignored), &locked);
        let started = Instant::now();
        let args = ["ws", "restore", "alpha", "--json", flag];
        let waits = [SHORT_WAITS[0], ("CHECKPOINT_TEST_WAIT_LIMIT_MS", "20000")];
        let out = gone.sb().ckpt_env(&waits, &args);
        let took = started.elapsed();
        let case = format!("{seam}, {flag}, {took:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(out.code, 0, "{case}");
        assert!(took < Duration::from_secs(20), "it was waited for: {case}");
        if flag == "--yes" {
            assert_eq!(gone.w.state(), "ready", "{case}");
        } else {
            assert_eq!(gone.w.state(), "reclaimed", "{case}");
            assert!(notes(&json(&out)).contains("could not be read"), "{case}");
        }
        program.release();
        assert!(locked.exists(), "{case}");
    }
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

/// Only ckpt on Linux recycles, and goes on with a restore of what was
/// recycled. Here both verbs say so, and how the files come back.
#[test]
fn a_recycled_workspace_is_told_how_its_files_come_back() {
    for restoring in [false, true] {
        let gone = plain("stopped-it's-recycled");
        let sb = gone.sb();
        if restoring {
            gone.killed(&[], "ws-restore:staged-recorded-unplaced");
        }
        let mut record = sb.record(&gone.w.id).into_object().unwrap();
        let op = text(&sb.record(&gone.w.id), &["reclaim", "op"]).to_string();
        let mut recycle = JsonObject::new();
        for key in [
            "into_id",
            "into_name",
            "rev",
            "commit",
            "checkpoint",
            "common_dir",
            "staging",
            "marker_nonce",
            "ignore_digest",
            "dir_identity",
            "started_at",
        ] {
            recycle.set(key, JsonValue::from("x"));
        }
        recycle.set("op", JsonValue::from(op.as_str()));
        recycle.set("phase", JsonValue::from("done"));
        let rescue = get(&sb.record(&gone.w.id), &["reclaim", "rescue_checkpoints"]).clone();
        recycle.set("rescue_checkpoints", rescue);
        record.set("recycle", JsonValue::Object(recycle));
        if !restoring {
            record.set("state", JsonValue::from("recycled"));
        }
        let file = format!("{}.json", gone.w.id);
        let bytes = checkpoint_format::canonical_bytes(&JsonValue::Object(record)).unwrap();
        std::fs::write(sb.store().join("workspaces").join(file), bytes).unwrap();

        let listed = sb.ckpt(&["ws", "list", "--all"]);
        let mut said = vec![format!("{}{}", listed.stdout, listed.stderr)];
        for flag in ["--yes", "--dry-run", "--abandon"] {
            let (code, message) = refusal(&gone.restore(&[flag]));
            if flag == "--abandon" && !restoring {
                assert!(["ws/recycled", "ws/not-restoring"].contains(&code.as_str()));
            } else {
                assert_eq!(code, "ws/recycled", "{flag}: {message}");
            }
            said.push(message);
        }
        let back = sb.0.join(format!("files-{restoring}"));
        std::fs::create_dir(&back).unwrap();
        let commands = shell::advised(&said[1], "restore-files");
        assert_eq!(commands.len(), 1, "{}", said[1]);
        assert!(said[0].contains(commands[0]), "{}", said[0]);
        let root = format!("'{}'", back.display().to_string().replace('\'', "''"));
        let command = commands[0]
            .replace("'<empty dir>'", &root)
            .replace("--dry-run", "--yes");
        let done = shell::pasted(&sb.0, &command);
        assert_eq!(done.code, 0, "{command}: {}{}", done.stdout, done.stderr);
        assert_eq!(work_in(&back), gone.work);
    }
}

/// A name with a double quote, which an older ckpt gave: no command could pass
/// it on, so the workspace is named by its id.
#[test]
fn a_name_that_powershell_does_not_pass_on() {
    let gone = plain("stopped-quoted");
    let sb = gone.sb();
    let mut record = sb.record(&gone.w.id).into_object().unwrap();
    record.set("name", JsonValue::from("al\"pha"));
    let file = format!("{}.json", gone.w.id);
    let bytes = checkpoint_format::canonical_bytes(&JsonValue::Object(record)).unwrap();
    std::fs::write(sb.store().join("workspaces").join(file), bytes).unwrap();
    gone.killed(&[], "ws-restore:staged-recorded-unplaced");
    let listed = sb.ckpt(&["ws", "list"]).stdout;
    let commands = shell::advised(&listed, "--yes");
    assert_eq!(commands.len(), 1, "{listed}");
    assert!(commands[0].contains(&gone.w.id), "{listed}");
    let done = shell::pasted(&sb.0, commands[0]);
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    assert_eq!(work_in(&gone.w.tree), gone.work);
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

/// The same with the container of an earlier attempt, which the record names as
/// the folder was spelled then.
#[test]
fn a_container_recorded_in_other_letter_case() {
    for flag in ["--yes", "--abandon"] {
        let gone = plain("stopped-case-left");
        gone.killed(&[], "ws-restore:staged-recorded-unplaced");
        let out = gone.restore(&["--abandon"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        let parent = gone.parent().to_path_buf();
        let upper = parent.file_name().unwrap().to_ascii_uppercase();
        std::fs::rename(&parent, parent.with_file_name(upper)).unwrap();
        gone.killed(&[], "ws-restore:staged-recorded-unplaced");
        let record = gone.sb().record(&gone.w.id);
        // The earlier one in a list of its own (H195).
        for list in ["staging", "staging_left"] {
            let staging = get(&record, &["restore", list]).as_array().unwrap();
            assert_eq!(staging.len(), 1, "{list}: {staging:?}");
        }
        let out = gone.restore(&[flag]);
        assert_eq!(out.code, 0, "{flag}: {}{}", out.stdout, out.stderr);
        let state = if flag == "--yes" {
            "ready"
        } else {
            "reclaimed"
        };
        assert_eq!(gone.w.state(), state);
    }
}

/// An error before Git knows the workspace leaves nothing of the run: not the
/// container, not the private registration, not a record that says `restoring`.
#[test]
fn an_error_before_the_registration_is_undone() {
    let gone = linked("stopped-undone");
    let project = gone.sb().project();
    let exclude = project.join(".git/info/exclude");
    let text = std::fs::read_to_string(&exclude).unwrap_or_default();
    let out = gone.paused(&[], STAGED, || {
        let marker = format!("{MARKER}\n");
        std::fs::write(&exclude, text.replace(&marker, "")).unwrap();
        run("attrib", &[&"+R", &exclude]);
    });
    run("attrib", &[&"-R", &exclude]);
    let (code, message) = refusal(&out);
    assert_eq!(code, "ws/restore-git-unfinished", "{message}");
    gone.still_gone();
    let staging = project.join(".git/ckpt-staging");
    assert_eq!(std::fs::read_dir(staging).unwrap().count(), 0, "{message}");
    gone.comes_back();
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
