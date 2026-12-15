//! A program that uses the tree: refused, named, nothing touched.

use std::path::Path;

use super::holder::{Break, Hold, Holder, Lease, GENERIC_READ, READ_WRITE};
use super::*;

/// A copy of a system DLL at `path`.
pub fn dll(path: &Path) {
    let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::copy(system.join("version.dll"), path).unwrap();
}

/// What only the rename cannot pass (a delete would go through: each of these
/// shares it): the dry run
/// has nothing to say, and `--yes` refuses when Windows refuses the rename,
/// after up to two seconds, with the tree in place and the record `ready`.
#[test]
fn a_program_that_only_keeps_the_tree_from_moving_is_named() {
    let w = World::new("in-use-rename");
    std::fs::write(w.at("notes/todo.md:side"), "a stream\n").unwrap();
    let before = everything(&w.tree);
    let shared = Hold::Open(GENERIC_READ, SHARE_ALL);
    for (hold, held, how, path) in [
        (shared, "notes/todo.md", "file", "notes/todo.md"),
        (shared, "build/out.bin", "file", "build/out.bin"),
        (shared, "notes/todo.md:side", "stream", "notes/todo.md:side"),
    ] {
        let program = Holder::new(hold, &w.at(held));
        let dry = w.reclaim(&["--dry-run", "--json"]);
        assert_eq!(dry.code, 0, "{held}: {}{}", dry.stdout, dry.stderr);
        let out = w.reclaim(&["--yes", "--json"]);
        assert_eq!(out.code, 1, "{held}: {}{}", out.stdout, out.stderr);
        let refusal = json(&out);
        assert_eq!(text(&refusal, &["code"]), "ws/in-use", "{held}");
        let row = holder_row(get(&refusal, &["details"]), program.pid);
        assert_eq!(text(row, &["how"]), how, "{held}");
        assert_eq!(text(row, &["path"]), path, "{held}");
        // Windows does not always say whose program it is (`null`).
        assert_ne!(get(row, &["mine"]), &JsonValue::Bool(false), "{held}");
        let message = text(&refusal, &["message"]);
        assert!(
            message.contains(&format!("(pid {})", program.pid))
                && message.contains("The tree was left in place and nothing was deleted"),
            "{held}: {message}"
        );
        program.release();
        w.untouched(&before);
    }
    w.finishes(&before);
}

/// A terminal opened in the tree, at its top or anywhere below, and a file
/// watcher: the plan knows already.
#[test]
fn a_program_that_works_in_a_folder_of_the_tree_is_named_by_the_plan() {
    let w = World::new("in-use-cwd");
    let before = everything(&w.tree);
    for (hold, folder, path) in [
        (Hold::Cwd, "", "."),
        (Hold::Cwd, "notes/deep", "notes/deep"),
        (Hold::Cwd, "build/sub", "build/sub"),
        (Hold::Watch, "notes", "notes"),
    ] {
        let program = Holder::new(hold, &w.at(folder));
        let plan = w.refused_by_plan("ws/in-use", 1);
        let row = holder_row(blocker(&plan, "ws/in-use"), program.pid);
        assert_eq!(text(row, &["how"]), "directory");
        assert_eq!(text(row, &["path"]), path);
        program.release();
    }
    w.finishes(&before);
}

/// A program that has a file mapped for reading only, and closed it, stops
/// neither the rename nor the delete: Windows keeps the file for it until it
/// ends. It loses nothing, and neither does the user.
#[test]
fn a_read_only_view_does_not_stop_a_reclaim() {
    let w = World::new("in-use-view");
    let before = everything(&w.tree);
    let view = Hold::View { writable: false };
    let program = Holder::new(view, &w.at("notes/todo.md"));
    w.finishes(&before);
    program.release();
}

/// What would stop a delete half way refuses in the plan, before anything is
/// saved: a DLL, a running program, a writable view, a file that shares no
/// delete. In the part that is rescued and in the part that is not.
#[test]
fn a_program_that_would_stop_the_delete_is_named_by_the_plan() {
    let w = World::new("in-use-delete");
    for part in ["notes", "build"] {
        dll(&w.at(&format!("{part}/lib.dll")));
        std::fs::copy(
            std::env::current_exe().unwrap(),
            w.at(&format!("{part}/app.exe")),
        )
        .unwrap();
        write(&w.tree, &format!("{part}/data.db"), &"d".repeat(9000));
    }
    let before = everything(&w.tree);
    for part in ["notes", "build"] {
        for what in ["lib.dll", "app.exe", "data.db", "data.db, open"] {
            let rel = format!("{part}/{}", what.split(',').next().unwrap());
            let file = w.at(&rel);
            let program = match what {
                "lib.dll" => Holder::new(Hold::Load, &file),
                "app.exe" => Holder::from_program(&file, Hold::Run, Path::new(".")),
                "data.db" => Holder::new(Hold::View { writable: true }, &file),
                _ => Holder::new(Hold::Open(READ_WRITE, READ_WRITE_SHARE), &file),
            };
            let plan = w.refused_by_plan("ws/in-use", 1);
            let row = holder_row(blocker(&plan, "ws/in-use"), program.pid);
            assert_eq!(text(row, &["path"]), rel);
            // What a person reads names the program too.
            let human = w.reclaim(&["--dry-run"]);
            assert!(
                human.stdout.contains(&format!("(pid {})", program.pid))
                    && human.stdout.contains(&rel),
                "{}",
                human.stdout
            );
            program.release();
        }
    }
    let _ = std::fs::remove_file(w.at("notes/app.exe"));
    w.finishes(&everything(&w.tree));
    drop(before);
}

/// The tests run elevated; a program that does not is seen all the same.
#[test]
fn a_program_without_elevation_is_named() {
    let w = World::new("in-use-standard");
    // The folder is this user's alone (B5), and the child is this user.
    let program = Holder::as_standard_user(Hold::Open(GENERIC_READ, 1), &w.at("notes/todo.md"));
    let plan = w.refused_by_plan("ws/in-use", 1);
    holder_row(blocker(&plan, "ws/in-use"), program.pid);
}

/// The looks at other programs leave ckpt out, so its own working directory is
/// asked about by itself. The text says what to do, and names no process.
#[test]
fn ckpt_running_in_the_workspace_says_to_leave_it() {
    let w = World::new("in-use-self");
    let before = everything(&w.tree);
    for (from, yes) in [("", "--dry-run"), ("", "--yes"), ("notes/deep", "--yes")] {
        let out = Command::new(ws_sandbox::BIN)
            .current_dir(w.at(from))
            .args(["ws", "reclaim", "alpha", yes, "--store"])
            .arg(w.sb.store())
            .output()
            .unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.code(), Some(1), "{from} {yes}: {said}");
        assert!(
            said.contains("ws/in-use") && said.contains("change to a folder outside"),
            "{from} {yes}: {said}"
        );
        assert!(w.sb.head(&w.id).is_none(), "it was saved");
        w.untouched(&before);
    }
    // A folder whose name only begins like the tree's is outside it.
    let beside = PathBuf::from(format!("{}-beside", w.tree.display()));
    std::fs::create_dir(&beside).unwrap();
    let out = Command::new(ws_sandbox::BIN)
        .current_dir(&beside)
        .args(["ws", "reclaim", "alpha", "--dry-run", "--store"])
        .arg(w.sb.store())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
}

/// Entries that give no answer refuse as "cannot tell", with samples, and are
/// never called "in use".
#[test]
fn what_cannot_be_looked_at_is_cannot_tell_and_not_in_use() {
    let w = World::new("in-use-unknown");
    write(&w.tree, "build/locked/inner.o", "x\n");
    let before = everything(&w.tree);
    let locked = ws_sandbox::unreadable(&w.at("build/locked")).expect("a deny entry binds us");
    for flag in ["--dry-run", "--yes"] {
        let out = w.reclaim(&[flag]);
        let said = format!("{}{}", out.stdout, out.stderr);
        assert_eq!(out.code, 3, "{said}");
        assert!(
            said.contains("ws/cannot-tell") && said.contains("build/locked"),
            "{said}"
        );
        assert!(!said.contains("in use"), "{said}");
    }
    drop(locked);
    w.untouched(&before);
}

/// Programs that have asked to be told first, and never answer (a hung sync
/// client). Each open that would wait for them is given up: a refusal, soon,
/// with the tree whole.
#[test]
fn a_program_that_never_answers_is_a_refusal_not_a_hang() {
    let w = World::new("in-use-lease");
    let before = everything(&w.tree);
    for lease in [
        Lease::Batch,
        Lease::Filter,
        Lease::ReadHandle,
        Lease::ReadWriteHandle,
    ] {
        for path in ["notes/todo.md", "build/out.bin", ".git", ".ckptignore"] {
            if path == ".ckptignore" && !w.at(path).exists() {
                continue;
            }
            let hold = Hold::Lease(lease, Break::Ignored);
            let program = Holder::new(hold, &w.at(path));
            let started = Instant::now();
            let child = Command::new(ws_sandbox::BIN)
                .current_dir(w.sb.project())
                .args(["ws", "reclaim", "alpha", "--yes", "--json"])
                .env("CHECKPOINT_ALLOW_TEST_HOOKS", "1")
                .env("CHECKPOINT_TEST_WAIT_LIMIT_MS", "300")
                // `git` waits for `.git` too, and is ended.
                .env("CKPT_GIT_TIMEOUT_SECS", "2")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let out = finish::finish(child, ENDS, path);
            let took = started.elapsed();
            eprintln!("{lease:?} {path}: {} after {took:?}", out.status);
            assert!(took < Duration::from_secs(60), "{lease:?} {path}: {took:?}");
            let refused = matches!(out.status.code(), Some(1..=3));
            assert!(refused, "{lease:?} {path}: {out:?}");
            program.release();
            w.untouched(&before);
        }
    }
    w.finishes(&before);
}
