//! `ws save`: the tree, the whole tree and nothing but the tree, onto the
//! workspace's own head, and nothing else of the store's.

use super::bindlink::bind_or_skip;
use super::holder::{Break, Hold, Holder, Lease, GENERIC_READ};
use super::*;

/// A workspace beside a saved project, and its id.
fn workspace(sb: &Sandbox) -> (PathBuf, String) {
    let tree = sb.tree("alpha");
    let made = adopts(sb, path_text(&tree));
    let id = text(&made, &["workspace", "workspace_id"]).to_string();
    (tree, id)
}

fn save(sb: &Sandbox) -> Out {
    sb.ckpt(&["ws", "save", "alpha", "--json"])
}

/// The files that the head `id` holds.
fn saved(sb: &Sandbox, id: &str) -> BTreeMap<String, Vec<u8>> {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = sb.0.join(format!("saved-{next}"));
    sb.restored(id, &dir);
    files(&dir)
}

fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let all = everything(dir).into_iter();
    all.filter(|(path, entry)| entry.0 == "file" && path != MARKER && !path.starts_with("target/"))
        .map(|(path, entry)| (path, entry.3))
        .collect()
}

/// `ckpt save` of the workspace's folder is refused however the folder is
/// written, from inside it too; the command it gives saves it, and the
/// project's head stays where it is through all of it.
#[test]
fn the_projects_head_never_moves() {
    let sb = Sandbox::new("save-heads");
    let (tree, id) = workspace(&sb);
    let heads = |sb: &Sandbox| -> BTreeMap<String, Vec<u8>> {
        let all = stored(sb).into_iter();
        all.filter(|(path, _)| path.starts_with("heads/") && !path.contains(&id))
            .collect()
    };
    let before = heads(&sb);
    ws_sandbox::link_dir(&sb.ws_dir(), &sb.0.join("junction"));
    let full = path_text(&tree).to_string();
    let store = sb.store();
    let ways = [
        full.clone(),
        full.to_uppercase(),
        full.replace('\\', "/"),
        format!(r"\\?\{full}"),
        path_text(&sb.0.join("junction").join("alpha")).to_string(),
    ];
    for given in &ways {
        for marked in [true, false] {
            let aside = sb.0.join("marker-aside");
            if !marked {
                // Known by the registry alone.
                std::fs::rename(tree.join(MARKER), &aside).unwrap();
            }
            for stated in [&[][..], &["--store", path_text(&store)]] {
                let out = sb.ckpt(&[&["save", "--root", given, "--json"], stated].concat());
                assert_eq!(out.code, 1, "{given}: {}{}", out.stdout, out.stderr);
                let doc = json(&out);
                assert_eq!(text(&doc, &["code"]), "save/workspace-tree", "{given}");
                let message = text(&doc, &["message"]);
                let command = shell::advised(message, "ws save");
                assert_eq!(command.len(), 1, "{message}");
                if marked && given == &ways[4] {
                    let out = shell::pasted(&sb.0, command[0]);
                    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
                }
            }
            if !marked {
                std::fs::rename(&aside, tree.join(MARKER)).unwrap();
            }
        }
        assert_eq!(heads(&sb), before, "{given}");
    }
    let record = sb.record(&id);
    assert_eq!(text(&record, &["rescue_head"]), id);
    write(&tree, "src/lib.rs", "pub fn b() {}\n");
    let inside = std::process::Command::new(ws_sandbox::BIN)
        .args(["ws", "save", ".", "--json"])
        .current_dir(&tree)
        .output()
        .unwrap();
    assert!(inside.status.success(), "{inside:?}");
    assert_eq!(heads(&sb), before);
    assert_eq!(saved(&sb, &id), files(&tree));
    ws_sandbox::unlink_dir(&sb.0.join("junction"));
}

/// What a bind link and a junction lead to is not in the workspace's
/// checkpoint. A save says what it left out, as `ckpt save` does.
#[test]
fn what_is_outside_the_tree_is_not_saved() {
    let sb = Sandbox::new("save-outside");
    let (tree, id) = workspace(&sb);
    let outside = sb.0.join("outside");
    write(&outside, "secret.txt", "not the workspace's\n");
    let inside = files(&tree);
    std::fs::create_dir(tree.join("bound")).unwrap();
    let Some(link) = bind_or_skip(&tree.join("bound"), &outside, false) else {
        return;
    };
    let out = save(&sb);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("files/mount-point-skipped"),
        "{}",
        out.stdout
    );
    let told = sb.ckpt(&["ws", "save", "alpha"]);
    assert!(
        told.stdout.contains("bound") || told.stderr.contains("bound"),
        "{}",
        told.stdout
    );
    assert_eq!(saved(&sb, &id), inside);
    drop(link);
    assert!(outside.join("secret.txt").exists());

    ws_sandbox::link_dir(&outside, &tree.join("junction"));
    let of_ws = save(&sb);
    // The same as `ckpt save` says of the same thing in a project.
    ws_sandbox::link_dir(&outside, &sb.project().join("junction"));
    let of_project = sb.ckpt(&["save", "--json"]);
    assert_eq!(
        of_ws.code, of_project.code,
        "{}{}",
        of_ws.stdout, of_project.stdout
    );
    if of_ws.code != 0 {
        let code = |out: &Out| text(&json(out), &["code"]).to_string();
        assert_eq!(code(&of_ws), code(&of_project));
    }
    assert_eq!(saved(&sb, &id), inside);
    for link in [tree.join("junction"), sb.project().join("junction")] {
        ws_sandbox::unlink_dir(&link);
    }
}

/// Read-only and hidden files, a path longer than 260 characters, empty files
/// and names that are not ASCII: every byte is saved, and the tree is as it
/// was.
#[test]
fn every_kind_of_file_is_saved() {
    let sb = Sandbox::new("save-kinds");
    let (tree, id) = workspace(&sb);
    let long = world::verbatim(&tree)
        .join("long-".repeat(30))
        .join("er-".repeat(40));
    std::fs::create_dir_all(&long).unwrap();
    std::fs::write(long.join("deep.txt"), "far down\n").unwrap();
    write(&tree, "fixed.txt", "read-only\n");
    write(&tree, "grüße 日本.txt", "hello\n");
    write(&tree, "empty", "");
    run("attrib", &[&"+R", &"+H", &"+S", &tree.join("fixed.txt")]);
    let before = seen(&tree);
    let out = save(&sb);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    unchanged(&seen(&tree), &before);
    assert_eq!(saved(&sb, &id), files(&tree));
    assert_eq!(text(&json(&save(&sb)), &["action"]), "unchanged");
}

/// A name that no checkpoint can spell is refused, as by `ckpt save`, and
/// nothing is saved.
#[test]
fn a_name_that_cannot_be_saved_is_refused() {
    let sb = Sandbox::new("save-names");
    let (tree, id) = workspace(&sb);
    let odd = world::verbatim(&tree).join("trail.");
    std::fs::write(&odd, "odd\n").unwrap();
    let of_ws = save(&sb);
    let project = world::verbatim(&sb.project()).join("trail.");
    std::fs::write(&project, "odd\n").unwrap();
    let of_project = sb.ckpt(&["save", "--json"]);
    assert_eq!((of_ws.code, of_project.code), (1, 1), "{}", of_ws.stdout);
    let code = |out: &Out| text(&json(out), &["code"]).to_string();
    assert_eq!(code(&of_ws), code(&of_project));
    assert!(sb.head(&id).is_none());
    std::fs::remove_file(&odd).unwrap();
    std::fs::remove_file(&project).unwrap();
    assert_eq!(save(&sb).code, 0);
}

/// Files that programs have open: one that shares its reads is saved, one that
/// does not is refused with its name, and one that a program never lets go does
/// not hang the save.
#[test]
fn files_that_other_programs_have_open() {
    let sb = Sandbox::new("save-open");
    let (tree, id) = workspace(&sb);
    let file = tree.join("docs/notes.md");
    let shared = Holder::new(Hold::Open(holder::READ_WRITE, 7), &file);
    assert_eq!(save(&sb).code, 0);
    shared.release();
    assert_eq!(saved(&sb, &id), files(&tree));
    let tip = sb.head(&id);

    write(&tree, "docs/notes.md", "edited\n");
    let closed = Holder::new(Hold::Open(GENERIC_READ, 0), &file);
    let out = save(&sb);
    assert_ne!(out.code, 0, "{}", out.stdout);
    assert!(out.stdout.contains("docs/notes.md"), "{}", out.stdout);
    assert_eq!(
        sb.head(&id),
        tip,
        "a save that left a file out moved the head"
    );
    closed.release();

    let stuck = Holder::new(Hold::Lease(Lease::Batch, Break::Ignored), &file);
    let env = [
        ("CHECKPOINT_ALLOW_TEST_HOOKS", "1"),
        ("CHECKPOINT_TEST_WAIT_LIMIT_MS", "1500"),
    ];
    let began = std::time::Instant::now();
    let out = sb.ckpt_env(&env, &["ws", "save", "alpha", "--json"]);
    assert!(began.elapsed() < world::ENDS);
    assert_ne!(out.code, 0, "{}", out.stdout);
    assert_eq!(sb.head(&id), tip);
    stuck.release();
    assert_eq!(save(&sb).code, 0);
    assert_eq!(saved(&sb, &id), files(&tree));
}

/// A workspace that lost its marker is not saved, and the command that is
/// given puts it back.
#[test]
fn a_lost_marker_is_repaired_as_the_refusal_says() {
    let sb = Sandbox::new("save-marker");
    let (tree, id) = workspace(&sb);
    std::fs::remove_file(tree.join(MARKER)).unwrap();
    let out = save(&sb);
    assert_eq!(out.code, 1, "{}", out.stdout);
    let doc = json(&out);
    assert_eq!(text(&doc, &["code"]), "ws/marker-missing");
    let command = shell::advised(text(&doc, &["message"]), "ws adopt");
    assert_eq!(command.len(), 1, "{doc:?}");
    let done = shell::pasted(&sb.0, command[0]);
    assert!(
        done.stdout.contains("marker rewritten"),
        "{}{}",
        done.stdout,
        done.stderr
    );
    assert_eq!(save(&sb).code, 0);
    assert!(sb.head(&id).is_some());
}

/// Before the project was saved nothing of a workspace is, and the command in
/// the refusal does the first half.
#[test]
fn the_project_is_saved_first_as_the_refusal_says() {
    let sb = Sandbox::bare("save-first");
    let (_, id) = workspace(&sb);
    let out = save(&sb);
    assert_eq!(out.code, 1, "{}", out.stdout);
    let doc = json(&out);
    assert_eq!(text(&doc, &["code"]), "ws/no-project-head");
    let command = shell::advised(text(&doc, &["message"]), "ckpt save");
    assert_eq!(command.len(), 1, "{doc:?}");
    let done = shell::pasted(&sb.0, command[0]);
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    assert_eq!(save(&sb).code, 0);
    assert!(sb.head(&id).is_some());
}

/// An edit that leaves a file's size and every time as they were is in the next
/// save: nothing is taken from what the save before it read.
#[test]
fn an_edit_that_the_times_do_not_show_is_saved() {
    let sb = Sandbox::new("save-times");
    let (tree, id) = workspace(&sb);
    let file = tree.join("docs/notes.md");
    let then = 133_000_000_000_000_000;
    std::fs::write(&file, "one\n").unwrap();
    holder::set_all_times(&file, then);
    assert_eq!(save(&sb).code, 0);
    let root = WinRootedDir::open(&tree).unwrap();
    let before = root.ntfs_facts("docs/notes.md").unwrap().unwrap();
    std::fs::write(&file, "two\n").unwrap();
    holder::set_all_times(&file, then);
    let now = root.ntfs_facts("docs/notes.md").unwrap().unwrap();
    let times = |of: &NtfsFacts| (of.last_write_time, of.change_time, of.size);
    assert_eq!(times(&now), times(&before));
    let out = save(&sb);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(saved(&sb, &id), files(&tree));
}

/// A file that grows while it is saved: the save refuses, or holds it as it
/// was at one moment.
#[test]
fn a_file_that_changes_while_it_is_read() {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    let sb = Sandbox::new("save-changing");
    let (tree, id) = workspace(&sb);
    write(&tree, "log.txt", &"0123456789abcde\n".repeat(200_000));
    /// Ends the writer also when the test fails, or the scope waits for ever.
    struct Stop<'a>(&'a AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    // 64 MiB, should a save never end.
    const MOST: usize = 4 << 20;
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let _stop = Stop(&stop);
        scope.spawn(|| {
            let mut how = std::fs::OpenOptions::new();
            let mut log = how.append(true).open(tree.join("log.txt")).unwrap();
            for _ in 0..MOST {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                log.write_all(b"0123456789abcde\n").unwrap();
            }
        });
        for _ in 0..5 {
            let tip = sb.head(&id);
            let out = save(&sb);
            if out.code != 0 {
                assert!(out.stdout.contains("log.txt"), "{}", out.stdout);
                assert_eq!(sb.head(&id), tip);
            }
        }
    });
    if sb.head(&id).is_some() {
        let held = &saved(&sb, &id)["log.txt"];
        let full = std::fs::read(tree.join("log.txt")).unwrap();
        assert!(full.starts_with(held));
    }
    assert_eq!(save(&sb).code, 0);
    assert_eq!(saved(&sb, &id), files(&tree));
}

/// As `lock_wait.rs` has it on Linux: each waits for the store.
#[test]
fn saves_of_different_workspaces_at_the_same_time() {
    let sb = Sandbox::new("save-race");
    let names: Vec<String> = (0..6).map(|at| format!("w{at}")).collect();
    let ids: Vec<String> = names
        .iter()
        .map(|name| {
            let tree = sb.tree(name);
            write(&tree, "own.txt", name);
            sb.adopt(&tree)
        })
        .collect();
    std::thread::scope(|scope| {
        for name in &names {
            let sb = &sb;
            scope.spawn(move || {
                let out = sb.ckpt(&["ws", "save", name]);
                assert_eq!(out.code, 0, "{name}: {}{}", out.stdout, out.stderr);
            });
        }
    });
    for (name, id) in names.iter().zip(&ids) {
        assert_eq!(saved(&sb, id), files(&sb.ws_dir().join(name)), "{name}");
    }
    assert_eq!(sb.ckpt(&["verify"]).code, 0);
}

/// A file with two names, line ends of Windows, a name that changed its letter
/// case only, and a named stream, which the checkpoint does not hold and the
/// save does not mention (HAZARDS W7): `ws adopt` is the one that tells.
#[test]
fn names_line_ends_and_streams() {
    let sb = Sandbox::new("save-forms");
    let (tree, id) = workspace(&sb);
    write(&tree, "docs/crlf.txt", "one\r\ntwo\r\n");
    std::fs::hard_link(tree.join("docs/crlf.txt"), tree.join("docs/second.txt")).unwrap();
    assert_eq!(save(&sb).code, 0);
    assert_eq!(saved(&sb, &id), files(&tree));
    assert_eq!(saved(&sb, &id)["docs/second.txt"], b"one\r\ntwo\r\n");

    // `saved` writes into a new folder, so the case of the name shows.
    std::fs::rename(tree.join("docs/crlf.txt"), tree.join("docs/CRLF.txt")).unwrap();
    let out = save(&sb);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&json(&out), &["action"]), "saved");
    let held = saved(&sb, &id);
    assert!(held.contains_key("docs/CRLF.txt") && !held.contains_key("docs/crlf.txt"));
    assert_eq!(held, files(&tree));

    let stream = tree.join("docs/CRLF.txt:note");
    std::fs::write(&stream, "not in the checkpoint").unwrap();
    let out = sb.ckpt(&["ws", "save", "alpha"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!out.stdout.contains("stream"), "{}", out.stdout);
    assert_eq!(saved(&sb, &id), files(&tree));
    assert_eq!(
        std::fs::read_to_string(&stream).unwrap(),
        "not in the checkpoint"
    );
    // By each of its two names.
    let told = adopts(&sb, path_text(&tree));
    assert_eq!(ws_sandbox::int(&told, &["named_streams", "entries"]), 2);
}

/// The plan of a reclaim, where the project was never saved: it says so, as
/// JSON too, and what to run first.
#[test]
fn a_plan_for_a_project_that_was_never_saved() {
    let sb = Sandbox::bare("save-plan");
    let (tree, _) = workspace(&sb);
    let before = everything(&tree);
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]);
    let doc = json(&out);
    let blocker = world::blocker(&doc, "ws/no-project-head");
    let command = shell::advised(text(blocker, &["message"]), "ckpt save");
    assert_eq!(command.len(), 1, "{doc:?}");
    assert_ne!(out.code, 0);
    same(&everything(&tree), &before);
    assert_eq!(shell::pasted(&sb.0, command[0]).code, 0);
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

/// A workspace that got a name like a flag before that was refused: no command
/// can name it, and its id works everywhere.
#[test]
fn a_workspace_named_like_a_flag_is_used_by_its_id() {
    let sb = Sandbox::new("save-flag");
    let (tree, id) = workspace(&sb);
    let file = sb.store().join("workspaces").join(format!("{id}.json"));
    let record = std::fs::read_to_string(&file).unwrap();
    let renamed = record.replace("\"name\":\"alpha\"", "\"name\":\"--foo\"");
    assert_ne!(record, renamed);
    std::fs::write(&file, renamed).unwrap();
    assert_eq!(text(&records(&sb)[0], &["name"]), "--foo");
    for args in [
        &["ws", "save", &id][..],
        &["ws", "status", path_text(&tree)],
        &["ws", "path", &id],
        &["ws", "release", &id],
        &["ws", "release", &id, "--undo"],
        &["ws", "reclaim", &id, "--dry-run"],
        &["ws", "reclaim", &id, "--yes"],
    ] {
        let out = sb.ckpt(args);
        assert_eq!(out.code, 0, "{args:?}: {}{}", out.stdout, out.stderr);
    }
    assert!(!tree.exists());
}
