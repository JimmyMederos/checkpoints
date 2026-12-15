//! A reclaim that is stopped, anywhere, by a kill or by a program: the tree
//! or its rescue is whole, and the next run finishes.

use super::holder::{Break, Hold, Holder, Lease, GENERIC_READ};
use super::in_use::dll;
use super::*;

const BEFORE_RENAME: &str = "ws-reclaim:intent-recorded-before-rename";
const BEFORE_DELETE: &str = "ws-reclaim:deleting-recorded-before-delete";

/// Every seam at which the tree is still whole, and where it then stands.
const WHOLE: [(&str, bool); 7] = [
    ("ws-reclaim:rescue-saved-unverified", false),
    ("ws-reclaim:rescue-verified-intent-unwritten", false),
    ("ws-reclaim:intent-recorded-tree-in-place", false),
    ("ws-reclaim:renamed-to-trash-unverified", true),
    ("ws-reclaim:trash-verified-rescue-unstamped", true),
    ("ws-reclaim:rescue-stamped-deleting-unrecorded", true),
    ("ws-reclaim:deleting-recorded-nothing-deleted", true),
];
/// And those after the first file went.
const PARTLY: [&str; 4] = [
    "ws-reclaim:mid-delete",
    "ws-reclaim:contents-deleted-root-standing",
    "ws-reclaim:tree-gone-record-unfinished",
    "ws-reclaim:vcs-cleaned-record-unfinished",
];

#[test]
fn the_seams_here_are_every_seam_of_ws_reclaim() {
    let mut here: Vec<&str> = WHOLE.iter().map(|(seam, _)| *seam).chain(PARTLY).collect();
    let mut declared: Vec<&str> = checkpoint_format::seam::WS_CRASH_POINTS
        .iter()
        .copied()
        .filter(|seam| seam.starts_with("ws-reclaim:"))
        .collect();
    here.sort_unstable();
    declared.sort_unstable();
    assert_eq!(here, declared);
}

/// Killed at each seam: the tree is whole, or the rescue is; and the next run
/// ends it.
#[test]
fn killed_at_any_seam_the_tree_or_its_rescue_is_whole_and_the_next_run_finishes() {
    for (seam, moved) in WHOLE {
        let w = World::new("stopped-kill");
        let before = everything(&w.tree);
        w.killed(seam);
        assert_eq!(w.tree.exists(), !moved, "{seam}");
        let stands = if moved { w.trashed() } else { w.tree.clone() };
        same(&everything(&stands), &before);
        w.finishes(&before);
    }
    for seam in PARTLY {
        let w = World::new("stopped-kill");
        let before = everything(&w.tree);
        w.killed(seam);
        assert!(!w.tree.exists(), "{seam}");
        w.rescue_holds(&before);
        w.finishes(&before);
    }
}

/// Killed at each seam, and then a program uses the tree, wherever it stands:
/// the next run refuses and names it, a tree that was whole is whole, in its
/// own place again when nothing was deleted, and the run after that finishes.
#[test]
fn a_program_that_uses_a_stopped_tree_is_named_and_the_tree_is_rolled_back() {
    for (seam, moved) in WHOLE {
        for load in [false, true] {
            let w = World::new("stopped-held");
            dll(&w.at("notes/lib.dll"));
            let before = everything(&w.tree);
            w.killed(seam);
            let stands = if moved { w.trashed() } else { w.tree.clone() };
            let program = if load {
                Holder::new(Hold::Load, &stands.join("notes/lib.dll"))
            } else {
                let only_to_read = Hold::Open(GENERIC_READ, READ_WRITE_SHARE);
                Holder::new(only_to_read, &stands.join("notes/todo.md"))
            };
            let out = w.reclaim(&["--yes", "--json"]);
            assert_eq!(out.code, 1, "{seam}: {}{}", out.stdout, out.stderr);
            let refusal = json(&out);
            assert_eq!(text(&refusal, &["code"]), "ws/in-use", "{seam}");
            holder_row(get(&refusal, &["details"]), program.pid);
            let stands = if w.tree.exists() {
                w.tree.clone()
            } else {
                w.trashed()
            };
            same(&everything(&stands), &before);
            program.release();
            w.finishes(&before);
        }
    }
}

/// Nothing ckpt has open keeps its own tree from going back: what the plan
/// asked is different once the tree is in the trash (a commit that is nowhere
/// else), so the tree is moved back, from every seam before the first delete.
#[test]
fn a_tree_that_must_not_go_after_all_is_moved_back_from_every_seam() {
    for (seam, moved) in WHOLE {
        // Once the record says `deleting`, the tree stays where it is.
        let goes_back = moved && seam != "ws-reclaim:deleting-recorded-nothing-deleted";
        if !goes_back {
            continue;
        }
        let w = World::new("stopped-back");
        w.killed(seam);
        let before = everything(&w.trashed());
        write(
            &w.trashed(),
            "build/new/.git/HEAD",
            "ref: refs/heads/main\n",
        );
        let out = w.reclaim(&["--yes", "--json"]);
        assert_eq!(out.code, 1, "{seam}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stdout.contains("ws/nested-vcs-ignored"),
            "{seam}: {}",
            out.stdout
        );
        std::fs::remove_dir_all(w.at("build/new")).unwrap();
        let mut now = everything(&w.tree);
        // Its time moved with the folder made and removed here.
        now.insert("build".into(), before["build"].clone());
        same(&now, &before);
        assert_eq!(w.state(), "ready", "{seam}");
        w.finishes(&before);
    }
}

/// A program that begins to use the tree after the last look, just before the
/// rename: Windows refuses the rename, and the record goes back to `ready`.
#[test]
fn a_program_that_comes_before_the_rename_stops_it() {
    let w = World::new("stopped-rename");
    let before = everything(&w.tree);
    let mut program = None;
    let out = w.paused(BEFORE_RENAME, &[], || {
        assert_eq!(w.state(), "reclaiming");
        program = Some(Holder::new(Hold::Cwd, &w.at("notes")));
    });
    let program = program.unwrap();
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let refusal = json(&out);
    assert_eq!(text(&refusal, &["code"]), "ws/in-use");
    holder_row(get(&refusal, &["details"]), program.pid);
    w.untouched(&before);
    program.release();
    w.finishes(&before);
}

/// One that lets go within the two seconds stops nothing.
#[test]
fn a_program_that_passes_through_is_waited_for() {
    let w = World::new("stopped-passing");
    let before = everything(&w.tree);
    let passing = std::cell::RefCell::new(None);
    let out = w.paused(BEFORE_RENAME, &[], || {
        let program = Holder::new(Hold::Cwd, &w.at("notes"));
        *passing.borrow_mut() = Some(std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(450));
            program.release();
        }));
    });
    passing.take().unwrap().join().unwrap();
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    w.rescue_holds(&before);
}

/// A DLL loaded after the last look stops the delete at that file, half way:
/// the program is named, the rescue is whole, what is left is still there, and
/// the next run ends it.
#[test]
fn a_library_loaded_after_the_last_look_stops_the_delete_half_way() {
    for lib in ["notes/lib.dll", "build/lib.dll"] {
        let w = World::new("stopped-dll");
        dll(&w.at(lib));
        let before = everything(&w.tree);
        let mut program = None;
        let out = w.paused(BEFORE_DELETE, &[], || {
            program = Some(Holder::new(Hold::Load, &w.trashed().join(lib)));
        });
        let program = program.unwrap();
        assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
        let message = text(&json(&out), &["message"]).to_string();
        assert!(
            message.contains(&format!("(pid {})", program.pid)) && message.contains(lib),
            "{message}"
        );
        assert_eq!(w.state(), "reclaiming");
        assert!(w.trashed().join(lib).exists());
        w.rescue_holds(&before);
        // Still loaded: refused again, and named again, before any more goes.
        let left = everything(&w.trashed());
        let out = w.reclaim(&["--yes", "--json"]);
        assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
        holder_row(get(&json(&out), &["details"]), program.pid);
        same(&everything(&w.trashed()), &left);
        program.release();
        w.finishes(&before);
    }
}

/// A placeholder or a case-sensitive folder that turns up while a reclaim is
/// stopped is seen before anything more goes.
#[test]
fn what_turns_up_in_a_stopped_tree_is_seen_before_the_delete() {
    for (seam, moved) in WHOLE {
        let w = World::new("stopped-tag");
        w.killed(seam);
        let stands = if moved { w.trashed() } else { w.tree.clone() };
        let point = holder::ForeignPoint::set(&stands.join("build/sub/lib.o"));
        let before = everything(&stands);
        let out = w.reclaim(&["--yes", "--json"]);
        assert_eq!(out.code, 1, "{seam}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stdout.contains("build/sub/lib.o"),
            "{seam}: {}",
            out.stdout
        );
        let stands = if w.tree.exists() {
            w.tree.clone()
        } else {
            w.trashed()
        };
        same(&everything(&stands), &before);
        point.remove_at(&stands.join("build/sub/lib.o"));
        w.finishes(&everything(&stands));
    }
}

/// A program that asked to be told first and never answers, met by the delete
/// itself, at a file or at the folder the tree is: given up after the limit,
/// named (one that only reads is seen by the thorough look alone), resumable.
#[test]
fn a_program_that_never_answers_stops_the_delete_and_not_for_ever() {
    for (lease, held) in [
        (Lease::Batch, "build/out.bin"),
        (Lease::ReadHandle, "build/out.bin"),
        (Lease::ReadHandle, "notes/todo.md"),
        (Lease::ReadHandle, ""),
    ] {
        let what = format!("{lease:?} on {held:?}");
        let w = World::new("stopped-lease");
        let before = everything(&w.tree);
        let env = [
            ("CHECKPOINT_ALLOW_TEST_HOOKS", "1"),
            ("CHECKPOINT_TEST_WAIT_LIMIT_MS", "300"),
        ];
        let mut program = None;
        let started = Instant::now();
        let out = w.paused(BEFORE_DELETE, &env, || {
            let hold = Hold::Lease(lease, Break::Ignored);
            program = Some(Holder::new(hold, &w.trashed().join(held)));
        });
        let program = program.unwrap();
        assert!(started.elapsed() < Duration::from_secs(60), "{what}");
        assert_eq!(out.code, 1, "{what}: {}{}", out.stdout, out.stderr);
        let refusal = json(&out);
        assert_eq!(text(&refusal, &["code"]), "ws/delete-failed", "{what}");
        let row = holder_row(get(&refusal, &["details"]), program.pid);
        let path = if held.is_empty() { "." } else { held };
        assert_eq!(text(row, &["path"]), path, "{what}");
        let message = text(&refusal, &["message"]);
        assert!(
            message.contains(&format!("(pid {})", program.pid)),
            "{what}: {message}"
        );
        assert_eq!(w.state(), "reclaiming", "{what}");
        assert!(w.trashed().join(held).exists(), "{what}");
        w.rescue_holds(&before);
        program.release();
        w.finishes(&before);
    }
}

/// A cloud placeholder that turns up after the last look, which shows no tag:
/// what deletes refuses it on its own handle. It stays, the run stops there,
/// the next one stops before anything more goes, and once it is an ordinary
/// file again a run finishes.
#[test]
fn a_placeholder_that_comes_after_the_last_look_stays_and_stops_the_run() {
    let env = [
        ("CHECKPOINT_ALLOW_TEST_HOOKS", "1"),
        ("CHECKPOINT_TEST_OFFLINE_IS_RECALLED", "1"),
    ];
    for late in [
        "build/out.bin",
        "notes/todo.md",
        "build/sub",
        "notes/deep",
        "",
    ] {
        let w = World::new("stopped-recall");
        let before = everything(&w.tree);
        let place = || match late {
            // Not `join("")`: attrib passes a path that ends in `\` by.
            "" => w.trashed(),
            late => w.trashed().join(late),
        };
        let mut reader = None;
        let out = w.paused(BEFORE_DELETE, &env, || {
            run("attrib", &[&"+O", &place()]);
            // One that is in nobody's way, and is not the reason either.
            let reads = Hold::Open(GENERIC_READ, 7);
            reader = (late == "notes/todo.md").then(|| Holder::new(reads, &place()));
        });
        drop(reader);
        assert_eq!(out.code, 1, "{late}: {}{}", out.stdout, out.stderr);
        let refusal = json(&out);
        let details = get(&refusal, &["details"]).as_object();
        let named = details.and_then(|details| details.get("holders"));
        assert!(named.is_none(), "{late}: {}", out.stdout);
        let message = text(&refusal, &["message"]).to_string();
        assert!(
            message.contains("content is not on this disk"),
            "{late}: {message}"
        );
        assert_eq!(w.state(), "reclaiming", "{late}");
        let stays = place();
        assert!(stays.exists(), "{late}: it was deleted");
        if !late.is_empty() && stays.is_dir() {
            assert!(
                std::fs::read_dir(&stays).unwrap().next().is_some(),
                "{late}: it was emptied"
            );
        }
        w.rescue_holds(&before);
        let left = everything(&w.trashed());
        let args = ["ws", "reclaim", "alpha", "--yes", "--json"];
        let again = w.sb.ckpt_env(&env, &args);
        assert_eq!(again.code, 1, "{late}: {}{}", again.stdout, again.stderr);
        same(&everything(&w.trashed()), &left);
        run("attrib", &[&"-O", &stays]);
        w.finishes(&before);
    }
}

/// A step of more than two seconds is named on standard error, for a person
/// and not with `--json`; and the command ends (the thread that names it once
/// waited for the lock the command held, and the command for the thread).
#[test]
fn a_long_step_is_named_and_the_command_still_ends() {
    for (flags, named) in [(&["--yes"][..], true), (&["--yes", "--json"], false)] {
        let w = World::new("stopped-progress");
        let env = [
            ("CHECKPOINT_ALLOW_TEST_HOOKS", "1"),
            ("CHECKPOINT_TEST_WAIT_LIMIT_MS", "3500"),
        ];
        let mut program = None;
        let out = w.paused_with(flags, BEFORE_DELETE, &env, || {
            let hold = Hold::Lease(Lease::Batch, Break::Ignored);
            program = Some(Holder::new(hold, &w.trashed().join("build/out.bin")));
        });
        assert_ne!(out.code, 0, "{}{}", out.stdout, out.stderr);
        let said = out.stderr.contains("ckpt: deleting the tree (");
        assert_eq!(said, named, "{flags:?}: {}", out.stderr);
        program.unwrap().release();
        let done = w.reclaim(&["--yes"]);
        assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    }
}

/// The save takes long, and a program may begin to use the tree meanwhile: it
/// is asked again before anything is recorded or moved. A run that went on
/// would die at the seam after the record.
#[test]
fn a_library_loaded_during_the_save_is_seen_before_the_tree_is_moved() {
    let w = World::new("stopped-save");
    dll(&w.at("build/lib.dll"));
    let before = everything(&w.tree);
    let mut program = None;
    let env = [
        ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
        (
            "CHECKPOINT_CRASH_AT",
            "ws-reclaim:intent-recorded-tree-in-place",
        ),
    ];
    let out = w.paused("store:lock-held-before-work", &env, || {
        program = Some(Holder::new(Hold::Load, &w.at("build/lib.dll")));
    });
    let program = program.unwrap();
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let refusal = json(&out);
    assert_eq!(text(&refusal, &["code"]), "ws/in-use");
    holder_row(get(&refusal, &["details"]), program.pid);
    program.release();
    w.untouched(&before);
    w.finishes(&before);
}
