//! "No program uses it" is said only after every entry answered, and none was
//! in use: each way a program can use a tree keeps a stale run away from it.

use super::holder::{Break, Hold, Holder, Lease, GENERIC_READ, READ_WRITE};
use super::*;

const SHARED: Hold = Hold::Open(GENERIC_READ, SHARE_ALL);

/// A holder in a row of the report.
fn names(row: &JsonValue, program: &Holder, how: &str, path: &str) {
    let held = holder_row(row, program.pid);
    assert_eq!(text(held, &["how"]), how, "{path}");
    assert_eq!(text(held, &["path"]), path);
    // Windows does not always say whose program it is.
    assert_ne!(get(held, &["mine"]), &JsonValue::Bool(false), "{path}");
}

fn library(path: &Path) {
    let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
    std::fs::copy(system.join("version.dll"), path).unwrap();
}

/// Those that only the thorough look finds: nothing in a named reclaim's plan
/// would stop for them.
#[test]
fn a_program_that_only_reads_keeps_a_stale_run_away() {
    let w = World::new("use-reads");
    library(&w.at("build/lib.dll"));
    let view = |writable| Hold::View { writable };
    for (hold, held, how, path) in [
        (SHARED, "notes/todo.md", "file", "notes/todo.md"),
        (SHARED, "build/out.bin", "file", "build/out.bin"),
        (SHARED, "notes/todo.md::$DATA", "file", "notes/todo.md"),
        (view(false), "notes/todo.md", "file", "notes/todo.md"),
        (view(false), "build/out.bin", "file", "build/out.bin"),
    ] {
        let program = Holder::new(hold, &w.at(held));
        let row = w.skipped("stale/in-use", &["--idle", "0s"]);
        names(&row, &program, how, path);
        let why = &reasons(&row)["stale/in-use"];
        assert!(why.contains(&format!("(pid {})", program.pid)), "{why}");
        program.release();
    }
    // Let go of: the same tree is taken.
    let (_, doc) = stale(&w.sb, &["--dry-run", "--idle", "0s"]);
    assert_eq!(text(row(&doc, "alpha"), &["verdict"]), "candidate");
}

/// Those the plan of a named reclaim names as well.
#[test]
fn a_program_that_works_writes_or_runs_there_keeps_a_stale_run_away() {
    let w = World::new("use-works");
    library(&w.at("build/lib.dll"));
    std::fs::copy(std::env::current_exe().unwrap(), w.at("notes/app.exe")).unwrap();
    let writes = Hold::View { writable: true };
    let lease = Hold::Lease(Lease::ReadHandle, Break::Closes(0));
    for (hold, held, how, path) in [
        (Hold::Cwd, "", "directory", "."),
        (Hold::Cwd, "build/sub", "directory", "build/sub"),
        (Hold::Watch, "notes", "directory", "notes"),
        (SHARED, "notes/deep", "directory", "notes/deep"),
        (writes, "notes/todo.md", "file", "notes/todo.md"),
        (Hold::Load, "build/lib.dll", "file", "build/lib.dll"),
        (Hold::Run, "notes/app.exe", "file", "notes/app.exe"),
        (
            Hold::Open(READ_WRITE, READ_WRITE_SHARE),
            "build/out.bin",
            "file",
            "build/out.bin",
        ),
        (lease, "notes/todo.md", "file", "notes/todo.md"),
    ] {
        let program = match hold {
            Hold::Run => Holder::from_program(&w.at(held), Hold::Run, Path::new(".")),
            hold => Holder::new(hold, &w.at(held)),
        };
        let before = everything(&w.tree);
        let record = w.sb.record(&w.id);
        for run in ["--dry-run", "--yes"] {
            let (_, doc) = stale(&w.sb, &[run, "--idle", "0s"]);
            let alpha = row(&doc, "alpha");
            let codes = codes(alpha);
            assert!(
                codes == ["ws/in-use"] || codes == ["stale/in-use"],
                "{hold:?} {held}: {codes:?}"
            );
            assert_eq!(text(alpha, &["verdict"]), "skip");
            names(alpha, &program, how, path);
            w.untouched(&before);
            assert_eq!(w.sb.record(&w.id), record);
        }
        program.release();
    }
}

/// A file that does not say who uses one of its streams (the answer is made
/// up; the checks of the plan do not ask) is not a file that nobody uses.
#[test]
fn an_entry_that_gives_no_answer_is_never_called_free() {
    let w = World::new("use-unknown");
    std::fs::write(w.at("notes/todo.md:Zone.Identifier"), "[ZoneTransfer]\r\n").unwrap();
    let before = everything(&w.tree);
    let record = w.sb.record(&w.id);
    let env = [
        ("CHECKPOINT_ALLOW_TEST_HOOKS", "1"),
        ("CHECKPOINT_RS_FORCE_WIN32_ERROR", "open-stream=5"),
    ];
    for run in ["--dry-run", "--yes"] {
        let args = [&STALE[..], &[run, "--idle", "0s"]].concat();
        let out = w.sb.ckpt_env(&env, &args);
        assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
        let doc = json(&out);
        let alpha = row(&doc, "alpha");
        assert_eq!(codes(alpha), ["stale/use-unknown"]);
        assert_eq!(text(alpha, &["verdict"]), "cannot_tell");
        assert!(int(alpha, &["unanswered", "entries"]) > 0, "{alpha:?}");
        assert!(get(alpha, &["holders"]).as_array().unwrap().is_empty());
        assert!(run == "--dry-run" || action(&doc, "alpha").is_none());
        w.untouched(&before);
        assert_eq!(w.sb.record(&w.id), record);
    }
}

/// A stream is in no checkpoint, so a tree with one is not taken at all; a
/// program that has one open is named beside that by the plan's own look only
/// when it would stop a delete.
#[test]
fn a_program_that_has_a_stream_open_keeps_a_stale_run_away() {
    let w = World::new("use-stream");
    // The one stream that does not keep a tree from being taken.
    let stream = "notes/todo.md:Zone.Identifier";
    std::fs::write(w.at(stream), "[ZoneTransfer]\r\nZoneId=3\r\n").unwrap();
    let program = Holder::new(SHARED, &w.at(stream));
    let row = w.skipped("stale/in-use", &["--idle", "0s"]);
    names(&row, &program, "stream", stream);
    program.release();
}

/// A mapping made after the last look, just before the move: its file handles
/// are closed, so Windows moves the tree all the same. The look after the move
/// finds it, and the tree goes back with everything in it.
#[test]
fn a_mapping_made_just_before_the_move_brings_the_tree_back() {
    for writable in [true, false] {
        for held in ["notes/todo.md", "build/out.bin"] {
            let w = World::new("use-mapped");
            let before = everything(&w.tree);
            let args = [&STALE[..], &NOW[..]].concat();
            let mut program = None;
            let out = w.paused_command(&args, BEFORE_RENAME, &[], || {
                program = Some(Holder::new(Hold::View { writable }, &w.at(held)));
            });
            let program = program.unwrap();
            let doc = json(&out);
            let action = action(&doc, "alpha").unwrap();
            assert_eq!(text(action, &["result"]), "refused", "{}", out.stdout);
            assert_eq!(text(action, &["code"]), "ws/stale-in-use");
            let message = text(action, &["message"]);
            assert!(
                message.contains(&format!("(pid {})", program.pid))
                    && message.contains("moved back")
                    && message.contains(held),
                "{message}"
            );
            program.release();
            w.untouched(&before);
        }
    }
}

/// One made while the tree is saved is seen before the tree is moved at all.
#[test]
fn a_mapping_made_while_the_tree_is_saved_keeps_it_in_place() {
    let w = World::new("use-mapped-early");
    let before = everything(&w.tree);
    let args = [&STALE[..], &NOW[..]].concat();
    let mut program = None;
    let out = w.paused_command(&args, "store:lock-held-before-work", &[], || {
        let view = Hold::View { writable: true };
        program = Some(Holder::new(view, &w.at("build/out.bin")));
    });
    let program = program.unwrap();
    let doc = json(&out);
    let action = action(&doc, "alpha").unwrap();
    assert_eq!(text(action, &["code"]), "ws/in-use", "{action:?}");
    assert!(text(action, &["message"]).contains("left in place"));
    holder_row(action, program.pid);
    program.release();
    w.untouched(&before);
}

/// An entry that another account owns, or that gives no answer, once the tree
/// is in the trash: the tree goes back.
#[test]
fn what_is_not_this_users_or_not_known_after_the_move_brings_the_tree_back() {
    for (tag, code, said) in [
        ("use-owner", "ws/stale-in-use", "owned by another account"),
        ("use-unread", "ws/cannot-tell", "could not be looked at"),
    ] {
        let w = World::new(tag);
        let before = everything(&w.tree);
        let args = [&STALE[..], &NOW[..]].concat();
        let out = w.paused_command(&args, "ws-reclaim:moved-before-second-look", &[], || {
            // In the part that is in no checkpoint: the rescue is not asked.
            let part = w.trashed().join("build/sub");
            match tag {
                "use-owner" => run("icacls", &[&part.join("lib.o"), &"/setowner", &"*S-1-5-18"]),
                _ => run("icacls", &[&part, &"/deny", &"*S-1-1-0:(RD)"]),
            };
        });
        if tag == "use-unread" {
            let part = w.at("build/sub");
            run("icacls", &[&part, &"/remove:d", &"*S-1-1-0"]);
        }
        let doc = json(&out);
        let action = action(&doc, "alpha").unwrap();
        assert_eq!(text(action, &["code"]), code, "{action:?}");
        let message = text(action, &["message"]);
        assert!(message.contains(said), "{message}");
        assert!(message.contains("moved back"), "{message}");
        w.untouched(&before);
    }
}

pub const BEFORE_RENAME: &str = "ws-reclaim:intent-recorded-before-rename";

/// ckpt leaves itself out of those looks, so its own folder is asked about by
/// itself.
#[test]
fn a_stale_run_started_in_a_workspace_leaves_that_one_alone() {
    let w = World::new("use-self");
    let before = everything(&w.tree);
    let out = std::process::Command::new(ws_sandbox::BIN)
        .current_dir(w.at("notes"))
        .args([&STALE[..], &NOW[..], &["--store"]].concat())
        .arg(w.sb.store())
        .output()
        .unwrap();
    let doc = checkpoint_format::parse_json(&String::from_utf8_lossy(&out.stdout)).unwrap();
    assert_eq!(codes(row(&doc, "alpha")), ["ws/in-use"]);
    assert!(action(&doc, "alpha").is_none());
    w.untouched(&before);
}

/// A program of this user that does not run elevated is seen by a run that is.
#[test]
fn a_program_without_elevation_is_seen() {
    let w = World::new("use-standard");
    let program = Holder::as_standard_user(SHARED, &w.at("notes/todo.md"));
    let row = w.skipped("stale/in-use", &["--idle", "0s"]);
    names(&row, &program, "file", "notes/todo.md");
}
