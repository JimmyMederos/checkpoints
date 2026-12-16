//! What a stale run deletes with nobody watching, and what it never does.

use super::holder::{Hold, Holder};
use super::in_use::BEFORE_RENAME;
use super::*;

const SECOND_LOOK: &str = "ws-reclaim:moved-before-second-look";
const BEFORE_DELETE: &str = "ws-reclaim:deleting-recorded-before-delete";

fn add_stream(entry: &Path) {
    std::fs::write(format!("{}:late", entry.display()), "in no checkpoint\n").unwrap();
}

fn stream(entry: &Path) -> Option<String> {
    std::fs::read_to_string(format!("{}:late", entry.display())).ok()
}

/// Quarantine and purge end to end: every link goes as a link, and what it
/// leads to, and the other name of a hard link, stay as they are. (A link in
/// the part that is saved keeps a workspace from being taken at all.)
#[test]
fn what_is_outside_stays_through_quarantine_and_purge() {
    let w = World::new("trash-outside");
    let outside = w.sb.0.join("outside");
    write(&outside, "keep.txt", "not the workspace's\n");
    write(&outside, "below/keep.txt", "nor this\n");
    write(&outside, "twin.txt", "one file, two names\n");
    for part in ["build", "notes"] {
        std::fs::hard_link(outside.join("twin.txt"), w.at(part).join("twin.txt")).unwrap();
    }
    let in_notes = w.at("notes/file-link");
    for link in [&w.at("build/file-link"), &in_notes] {
        std::os::windows::fs::symlink_file(outside.join("keep.txt"), link).unwrap();
    }
    ws_sandbox::link_dir(&outside, &w.at("build/junction"));
    std::os::windows::fs::symlink_dir(&outside, w.at("build/dir-link")).unwrap();
    let before_outside = everything(&outside);
    w.skipped("fs/link-unsupported", &["--idle", "0s"]);
    std::fs::remove_file(&in_notes).unwrap();
    let work = everything(&w.tree);

    let held = w.quarantined();
    same(&everything(&held), &rescued_part(&work));
    assert!(!held.join("build").exists());
    same(&everything(&outside), &before_outside);
    let (out, doc) = stale(&w.sb, &["--yes", "--purge-only"]);
    assert_eq!(result(&doc), "purged", "{}", out.stdout);
    assert!(!w.trash().exists());
    same(&everything(&outside), &before_outside);
    let back = w.sb.restored(&w.id, &w.sb.0.join("back"));
    assert!(back.iter().any(|(path, _)| path == "notes/twin.txt"));
    same(&everything(&outside), &before_outside);
}

/// A folder that a bind link leads into is somebody else's: the workspace is
/// skipped, before anything is saved or moved.
#[test]
fn a_bind_link_in_a_workspace_keeps_it_out() {
    let w = World::new("trash-bind");
    let outside = w.sb.0.join("outside");
    write(&outside, "keep.txt", "not the workspace's\n");
    std::fs::create_dir(w.at("build/bound")).unwrap();
    let Some(link) = bindlink::bind_or_skip(&w.at("build/bound"), &outside, false) else {
        return;
    };
    let (_, doc) = stale(&w.sb, &NOW);
    assert_ne!(text(row(&doc, "alpha"), &["verdict"]), "candidate");
    assert!(action(&doc, "alpha").is_none());
    drop(link);
    assert!(w.tree.exists() && w.state() == "ready");
    assert!(outside.join("keep.txt").exists());
}

/// No checkpoint holds a named stream, and nobody reads a plan before a stale
/// run: a workspace with one is not taken, and the report says which file it is
/// and how to take it. The mark of a download does not count.
#[test]
fn a_workspace_with_named_streams_is_left_to_a_person() {
    let w = World::new("trash-streams");
    std::fs::write(w.at("notes/todo.md:Zone.Identifier"), "[ZoneTransfer]\r\n").unwrap();
    let (_, doc) = stale(&w.sb, &["--dry-run", "--idle", "0s"]);
    assert_eq!(text(row(&doc, "alpha"), &["verdict"]), "candidate");
    for entry in ["notes/todo.md", "build/out.bin", "notes/deep", ""] {
        let entry = w.at(entry);
        // `join("")` ends in a `\`.
        let entry = PathBuf::from(entry.to_str().unwrap().trim_end_matches('\\'));
        add_stream(&entry);
        let row = w.skipped("ws/named-streams", &["--idle", "0s"]);
        let why = reasons(&row)["ws/named-streams"].clone();
        assert!(
            why.contains("(late)") && why.contains("`ckpt ws reclaim alpha --store="),
            "{why}"
        );
        assert_eq!(stream(&entry).as_deref(), Some("in no checkpoint\n"));
        std::fs::remove_file(format!("{}:late", entry.display())).unwrap();
    }
}

/// One that is added after the report, up to the moment before the first file
/// goes, brings the tree back with everything in it.
#[test]
fn a_stream_added_while_a_run_goes_on_brings_the_tree_back() {
    for seam in [BEFORE_RENAME, SECOND_LOOK] {
        for entry in ["notes/todo.md", "build/sub/lib.o"] {
            let w = World::new("trash-late-stream");
            let args = [&STALE[..], &NOW[..]].concat();
            let before = everything(&w.tree);
            let out = w.paused_command(&args, seam, &[], || {
                let tree = if w.tree.exists() {
                    w.tree.clone()
                } else {
                    w.trashed()
                };
                add_stream(&tree.join(entry));
            });
            let doc = json(&out);
            let action = action(&doc, "alpha").unwrap();
            assert_eq!(text(action, &["code"]), "ws/streams-changed", "{seam}");
            assert_eq!(w.state(), "ready");
            assert!(stream(&w.at(entry)).is_some(), "{seam}: {entry}");
            let now = everything(&w.tree);
            assert!(now.iter().all(|(path, entry)| entry.3 == before[path].3));
            assert_eq!(now.len(), before.len());
        }
    }
}

/// One that is added while the tree waits in quarantine holds it.
#[test]
fn a_stream_added_in_quarantine_holds_the_tree() {
    let w = World::new("trash-quarantine-stream");
    let held = w.quarantined();
    add_stream(&held.join("notes/todo.md"));
    let before = everything(&held);
    let (_, doc) = stale(&w.sb, &["--yes", "--purge-only"]);
    let action = action(&doc, "alpha").unwrap();
    assert_eq!(text(action, &["result"]), "held", "{action:?}");
    assert!(text(action, &["message"]).contains("(late)"), "{action:?}");
    same(&everything(&held), &before);
    w.moved_back();
    assert!(stream(&w.at("notes/todo.md")).is_some());
}

/// Streams added after the very last look cannot be saved from the delete; the
/// run says how many went, and one that was killed says that it did not.
#[test]
fn every_stream_that_was_deleted_is_counted_over_every_run() {
    let purge = [&STALE[..], &["--yes", "--purge-only"]].concat();
    let deleted = |w: &World| {
        let record = w.sb.record(&w.id);
        (
            int(&record, &["reclaim", "streams", "deleted"]),
            get(&record, &["reclaim", "streams", "at_least"]) == &JsonValue::Bool(true),
        )
    };
    let w = World::new("trash-count");
    w.quarantined();
    assert_eq!(deleted(&w), (0, false));
    let out = w.paused_command(&purge, BEFORE_DELETE, &[], || {
        add_stream(&w.trashed().join("notes/todo.md"));
        add_stream(&w.trashed().join("notes/deep/er/more.md"));
    });
    let doc = json(&out);
    let row = action(&doc, "alpha").unwrap();
    assert_eq!(text(row, &["result"]), "purged", "{}", out.stdout);
    assert_eq!(int(row, &["named_streams_deleted"]), 2);
    assert_eq!(deleted(&w), (2, false));
    let record = w.sb.record(&w.id);
    let note = text(&record, &["reclaim", "note"]);
    assert!(note.contains("2 entries were deleted with named"), "{note}");

    // Killed part way, in the quarantine's delete and in the purge's: the count
    // is no longer exact, and is never said to be.
    for (seam, moved) in [
        ("ws-reclaim:quarantine-mid-free", false),
        ("ws-reclaim:mid-delete", true),
    ] {
        let w = World::new("trash-count-killed");
        if moved {
            w.quarantined();
        }
        let args = [&STALE[..], &NOW[..], &["--grace", "0s"]].concat();
        let crashed = w.sb.ckpt_crash(seam, &args);
        assert!(crashed.stdout.contains(seam), "{}", crashed.stdout);
        let record = w.sb.record(&w.id);
        let said = get(&record, &["reclaim", "streams", "deleting"]);
        assert_eq!(said, &JsonValue::Bool(true), "{seam}");
        let text = [&STALE[..3], &NOW[..], &["--grace", "0s"]].concat();
        let out = w.sb.ckpt(&text);
        assert_eq!(out.code, 0, "{}", out.stdout);
        let said = "a run that was interrupted did not say how many";
        assert!(out.stdout.contains(said), "{seam}: {}", out.stdout);
        if !moved {
            let (_, doc) = stale(&w.sb, &["--yes", "--purge-only"]);
            assert_eq!(result(&doc), "purged");
        }
        assert_eq!(w.state(), "reclaimed", "{seam}");
        assert_eq!(deleted(&w), (0, true), "{seam}");
    }
}

/// A purge killed half way is finished by the next stale run. A stream that
/// appeared in between was told to nobody, so that run stops, however often it
/// comes by; a person who runs the named command is told, and may go on.
#[test]
fn an_unattended_run_never_takes_a_new_stream_as_told() {
    let w = World::new("trash-unattended");
    let work = everything(&w.tree);
    w.quarantined();
    let purge = [&STALE[..], &["--yes", "--purge-only"]].concat();
    let crashed = w.sb.ckpt_crash("ws-reclaim:mid-delete", &purge);
    assert!(crashed.stdout.contains("mid-delete"), "{}", crashed.stdout);
    let held = w.trashed();
    let left = everything(&held);
    let file = left
        .iter()
        .find(|(path, entry)| entry.0 == "file" && !path.starts_with(".git"))
        .map(|(path, _)| held.join(path))
        .expect("something is left");
    add_stream(&file);
    for _ in 0..3 {
        let (out, doc) = stale(&w.sb, &["--yes", "--purge-only"]);
        let row = action(&doc, "alpha").unwrap();
        assert_eq!(text(row, &["code"]), "ws/streams-changed", "{}", out.stdout);
        assert!(stream(&file).is_some());
        assert_eq!(everything(&held).len(), left.len());
    }
    let told = w.reclaim(&["--yes", "--json"]);
    assert_eq!(text(&json(&told), &["code"]), "ws/streams-changed");
    assert!(stream(&file).is_some());
    w.finishes(&work);
    let record = w.sb.record(&w.id);
    assert_eq!(int(&record, &["reclaim", "streams", "deleted"]), 1);
}

/// Who uses a quarantined tree decides what a purge does with it. This user's
/// program: somebody found it, and nothing deletes it any more. One whose owner
/// is not known, or an entry that gives no answer: it may be over by itself, so
/// the tree stays where it is and the next run looks again.
#[test]
fn a_purge_leaves_a_tree_it_cannot_be_sure_of() {
    let w = World::new("trash-purge");
    let work = everything(&w.tree);
    let held = w.quarantined();
    let before = everything(&held);
    // An entry that nobody may list: no answer.
    let guard = ws_sandbox::unreadable(&held.join("notes/deep")).unwrap();
    let (out, doc) = stale(&w.sb, &["--yes", "--purge-only"]);
    assert_eq!(out.code, 3, "{}", out.stdout);
    assert_eq!(result(&doc), "cannot_tell");
    assert_eq!(w.state(), "quarantined");
    drop(guard);
    same(&everything(&held), &before);

    let program = Holder::new(Hold::View { writable: false }, &held.join("notes/todo.md"));
    let (_, doc) = stale(&w.sb, &["--yes", "--purge-only"]);
    let row = action(&doc, "alpha").unwrap();
    let mine = get(holder_row(row_details(row), program.pid), &["mine"]);
    let (result, state) = match mine {
        JsonValue::Bool(true) => ("held", "held"),
        _ => ("refused", "quarantined"),
    };
    assert_eq!(text(row, &["result"]), result, "{}", out.stdout);
    assert_eq!(w.state(), state);
    program.release();
    same(&everything(&held), &before);
    if state == "held" {
        w.moved_back();
        w.quarantined();
    }
    w.purges(&work);
}

/// A question to git that got no answer in a purge, once the tree matched its
/// rescue, may get one the next time: the tree stays where it is, whole, and no
/// person has to move it back first.
#[test]
fn a_purge_that_git_gives_no_answer_waits() {
    for hangs in [true, false] {
        let w = World::new("trash-no-answer");
        let work = everything(&w.tree);
        let held = w.quarantined();
        let before = everything(&held);
        let purge = [&STALE[..], &["--yes", "--purge-only"]].concat();
        let index = ws_sandbox::only_entry(&w.sb.project().join(".git/worktrees")).join("index");
        let good = std::fs::read(&index).unwrap();
        let bin = hangs.then(|| ws_sandbox::fake_git(&w.sb, ws_sandbox::FakeGit::Hangs));
        for _ in 0..2 {
            let out = if let Some(bin) = &bin {
                let path = ws_sandbox::path_with(bin);
                let env = [
                    ("PATH", path.to_str().unwrap()),
                    ("CKPT_GIT_TIMEOUT_SECS", "2"),
                ];
                w.sb.ckpt_env(&env, &purge)
            } else {
                std::fs::write(&index, "not an index").unwrap();
                w.sb.ckpt(&purge)
            };
            assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
            let doc = json(&out);
            let row = action(&doc, "alpha").unwrap();
            assert_eq!(text(row, &["result"]), "cannot_tell", "{row:?}");
            let said = text(row, &["message"]);
            assert!(
                said.contains("next stale reclaim looks at it again"),
                "{said}"
            );
            assert_eq!(w.state(), "reclaiming");
            same(&everything(&held), &before);
            let listed = w.sb.ckpt(&["ws", "list"]).stdout;
            assert!(listed.contains("a purge stopped part way"), "{listed}");
        }
        std::fs::write(&index, good).unwrap();
        w.purges(&work);
    }
}

/// An action's row holds what the refusal's details say of the programs.
fn row_details(row: &JsonValue) -> &JsonValue {
    row
}
