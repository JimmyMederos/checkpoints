//! The marker and Git's exclude file: written in place of nothing else, never
//! through a link, and taken back when the workspace cannot be recorded.

use super::holder::{Break, Hold, Holder, Lease};
use super::*;

const EXCLUDE: &str = ".git/info/exclude";

fn clone(sb: &Sandbox) -> PathBuf {
    let tree = sb.tree("alpha");
    git(&tree, &["init", "-q", "-b", "main"]);
    std::fs::create_dir_all(tree.join(".git/info")).unwrap();
    std::fs::write(tree.join(EXCLUDE), "theirs\r\n").unwrap();
    tree
}

fn excluded(doc: &JsonValue) -> Option<bool> {
    get(doc, &["git_excluded"]).as_bool()
}

/// Only the marker, the exclude line and what holds them differ.
#[test]
fn nothing_else_in_the_folder_changes() {
    let sb = Sandbox::new("marker-only");
    let tree = clone(&sb);
    let before = seen(&tree);
    assert_eq!(excluded(&adopts(&sb, path_text(&tree))), Some(true));
    let mut now = seen(&tree);
    now.remove(MARKER).expect("the marker");
    let line = now.remove(EXCLUDE).unwrap().0 .3;
    let line = String::from_utf8(line).unwrap();
    assert_eq!(line, format!("theirs\r\n\r\n{MARKER}\r\n"));
    let mut before = before;
    before.remove(EXCLUDE);
    for holds in [".", ".git/info", ".git"] {
        now.remove(holds);
        before.remove(holds);
    }
    unchanged(&now, &before);
    // Nothing at all the second time.
    let before = seen(&tree);
    adopts(&sb, path_text(&tree));
    unchanged(&seen(&tree), &before);
}

/// Something that is in the marker's place: a link or a folder is refused; a
/// file of any kind is replaced, and no other name of it changes.
#[test]
fn what_is_in_the_markers_place() {
    let sb = Sandbox::new("marker-place");
    let outside = sb.0.join("outside");
    write(&outside, "theirs.txt", "somebody's\n");
    let tree = sb.tree("alpha");
    let marker = tree.join(MARKER);
    type Make<'a> = &'a dyn Fn();
    let file_link = || {
        std::os::windows::fs::symlink_file(outside.join("theirs.txt"), &marker).unwrap();
    };
    let junction = || ws_sandbox::link_dir(&outside, &marker);
    let folder = || std::fs::create_dir(&marker).unwrap();
    let makes: [(&str, Make); 3] = [
        ("link", &file_link),
        ("junction", &junction),
        ("folder", &folder),
    ];
    for (what, make) in makes {
        make();
        let (before, theirs) = (seen(&tree), seen(&outside));
        let out = adopt(&sb, path_text(&tree), &[]);
        assert_ne!(out.code, 0, "{what}: {}", out.stdout);
        unchanged(&seen(&tree), &before);
        unchanged(&seen(&outside), &theirs);
        assert!(records(&sb).is_empty(), "{what}");
        if what == "link" {
            std::fs::remove_file(&marker).unwrap();
        } else {
            std::fs::remove_dir(&marker).unwrap();
        }
    }
    std::fs::hard_link(outside.join("theirs.txt"), &marker).unwrap();
    run("attrib", &[&"+R", &marker]);
    let (before, theirs) = (seen(&tree), seen(&outside));
    let out = adopt(&sb, path_text(&tree), &[]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    let said = text(&doc, &["message"]);
    assert!(said.contains("Nothing was registered"), "{said}");
    unchanged(&seen(&outside), &theirs);
    // A file was staged beside it and taken away again: only the folder shows.
    let (mut now, mut before) = (seen(&tree), before);
    now.remove(".");
    before.remove(".");
    unchanged(&now, &before);
    assert!(records(&sb).is_empty());
    let command = said.split('`').find(|part| part.starts_with("attrib "));
    assert_eq!(shell::pasted(&sb.0, command.expect("the command")).code, 0);
    adopts(&sb, path_text(&tree));
    let theirs = std::fs::read_to_string(outside.join("theirs.txt")).unwrap();
    assert_eq!(theirs, "somebody's\n");
    let marked = std::fs::read_to_string(&marker).unwrap();
    assert!(marked.contains("workspace_id"));
}

/// Git's exclude file that is a link, is in one, has another name, or is not
/// let go by a program, is left alone; the workspace is registered, and the
/// note says what Git will show.
#[test]
fn an_exclude_file_that_is_not_gits_alone_is_left_alone() {
    let sb = Sandbox::new("marker-exclude");
    let outside = sb.0.join("outside");
    write(&outside, "exclude", "somebody's\n");
    for (at, what) in ["link", "folder", "name", "open"].into_iter().enumerate() {
        let tree = sb.ws_dir().join(format!("tree-{at}"));
        write(&tree, "a.txt", "a\n");
        git(&tree, &["init", "-q", "-b", "main"]);
        let exclude = tree.join(EXCLUDE);
        let info = exclude.parent().unwrap();
        std::fs::create_dir_all(info).unwrap();
        let _ = std::fs::remove_file(&exclude);
        let mut held = None;
        match what {
            "link" => {
                std::os::windows::fs::symlink_file(outside.join("exclude"), &exclude).unwrap();
            }
            "folder" => {
                std::fs::remove_dir_all(info).unwrap();
                ws_sandbox::link_dir(&outside, info);
            }
            "name" => std::fs::hard_link(outside.join("exclude"), &exclude).unwrap(),
            _ => {
                std::fs::write(&exclude, "theirs\n").unwrap();
                // It shares its reads, so the folder can be looked at.
                let hold = Hold::Open(holder::GENERIC_READ, 1);
                held = Some(Holder::new(hold, &exclude));
            }
        }
        let theirs = seen(&outside);
        let out = sb.ckpt(&["ws", "adopt", path_text(&tree)]);
        assert_eq!(out.code, 0, "{what}: {}{}", out.stdout, out.stderr);
        let note = "could not add the marker to the repository's info/exclude";
        assert!(out.stdout.contains(note), "{what}: {}", out.stdout);
        unchanged(&seen(&outside), &theirs);
        let marked = std::fs::read_to_string(tree.join(MARKER)).unwrap();
        assert!(marked.contains("workspace_id"), "{what}");
        if let Some(held) = held {
            held.release();
            assert_eq!(std::fs::read_to_string(&exclude).unwrap(), "theirs\n");
            // Let go, the next one finishes it.
            assert_eq!(excluded(&adopts(&sb, path_text(&tree))), Some(true));
        }
        if what == "folder" {
            ws_sandbox::unlink_dir(info);
        }
    }
}

/// Takes the deny entry off a folder again, also when the test fails: it would
/// keep the test's folder from being removed.
struct Denied<'a>(&'a Path);

impl Drop for Denied<'_> {
    fn drop(&mut self) {
        let mut command = std::process::Command::new("icacls");
        let _ = command.arg(self.0).args(["/remove:d", "*S-1-1-0"]).output();
    }
}

/// `.git` is a link, or a file whose way to the repository leads through one:
/// the exclude file there is somebody else's, and Git's answer names it all the
/// same. A worktree's own file leads to its repository, which is fine.
#[test]
fn a_git_folder_behind_a_link_is_not_written_to() {
    let sb = Sandbox::new("marker-git-link");
    let theirs = sb.0.join("theirs");
    write(&theirs, "a.txt", "a\n");
    git(&theirs, &["init", "-q", "-b", "main"]);
    git(&theirs, &["add", "-A"]);
    git(&theirs, &["commit", "-q", "-m", "one"]);
    std::fs::create_dir_all(theirs.join(".git/info")).unwrap();
    let linked = sb.0.join("linked");
    ws_sandbox::link_dir(&theirs, &linked);
    let worktree = sb.ws_dir().join("worktree");
    git(
        &theirs,
        &["worktree", "add", "-q", path_text(&worktree), "-b", "side"],
    );

    // The folder itself is the link, and what it holds leads on without one.
    let admin = theirs.join(".git").join("worktrees").join("worktree");
    let direct = sb.0.join("direct");
    ws_sandbox::link_dir(&admin, &direct);
    let commondir = admin.join("commondir");
    let common = std::fs::read(&commondir).unwrap();

    let cases = [
        "junction",
        "file",
        "file of a worktree",
        "link",
        "link/",
        "link\\",
        "link/.",
        "commondir",
    ];
    for (at, what) in cases.into_iter().enumerate() {
        let tree = sb.ws_dir().join(format!("tree-{at}"));
        write(&tree, "a.txt", "a\n");
        let own = tree.join(".git");
        let through = path_text(&linked).replace('\\', "/");
        match what {
            "junction" => ws_sandbox::link_dir(&theirs.join(".git"), &own),
            "file" => std::fs::write(&own, format!("gitdir: {through}/.git\n")).unwrap(),
            "file of a worktree" => {
                let gitdir = format!("gitdir: {through}/.git/worktrees/worktree\n");
                std::fs::write(&own, gitdir).unwrap();
            }
            "commondir" => {
                std::fs::write(&commondir, format!("{through}/.git\n")).unwrap();
                let gitdir = format!("gitdir: {}\n", path_text(&admin).replace('\\', "/"));
                std::fs::write(&own, gitdir).unwrap();
            }
            _ => {
                let real = path_text(&theirs).replace('\\', "/");
                std::fs::write(&commondir, format!("{real}/.git\n")).unwrap();
                let end = what.strip_prefix("link").unwrap();
                let gitdir = format!("gitdir: {}{end}\n", path_text(&direct));
                std::fs::write(&own, gitdir).unwrap();
            }
        }
        // Git itself takes it.
        git(&tree, &["rev-parse", "--git-common-dir"]);
        let exclude = theirs.join(EXCLUDE);
        let before = std::fs::read(&exclude).ok();
        let made = adopts(&sb, path_text(&tree));
        assert_eq!(excluded(&made), Some(false), "{what}");
        assert_eq!(std::fs::read(&exclude).ok(), before, "{what}");
        let said = sb.ckpt(&["ws", "adopt", path_text(&tree)]).stdout;
        let note = "could not add the marker to the repository's info/exclude";
        assert!(said.contains(note), "{what}: {said}");
        if what == "junction" {
            ws_sandbox::unlink_dir(&own);
        }
    }
    std::fs::write(&commondir, common).unwrap();
    let made = adopts(&sb, path_text(&worktree));
    assert_eq!(excluded(&made), Some(true));
    let line = std::fs::read_to_string(theirs.join(EXCLUDE)).unwrap();
    assert!(line.contains(MARKER), "{line}");
    ws_sandbox::unlink_dir(&direct);
    ws_sandbox::unlink_dir(&linked);
}

/// The registry takes no record: the marker is taken back, and what was there
/// before is there again. When the registry cannot even be read to see that
/// there is none, the marker stays; the next adopt replaces it, as it says.
#[test]
fn a_record_that_cannot_be_written_takes_the_marker_back() {
    let world = world::World::new("marker-back");
    let sb = &world.sb;
    let registry = sb.store().join("workspaces");
    let tree = sb.tree("beta");
    let marker = tree.join(MARKER);
    let seam = checkpoint_format::seam::WS_ADOPT_PAUSE_POINTS[2];
    let args = ["ws", "adopt", path_text(&tree), "--json"];
    let refused = |during: &dyn Fn(&str)| {
        let out = world.paused_command(&args, seam, &[], || {
            let marked = std::fs::read_to_string(&marker).unwrap();
            let marked = checkpoint_format::parse_json_bytes(marked.as_bytes()).unwrap();
            during(text(&marked, &["workspace_id"]));
        });
        assert_ne!(out.code, 0, "{}", out.stdout);
        let said = text(&json(&out), &["message"]).to_string();
        assert!(said.contains("Nothing was registered"), "{said}");
        said
    };
    let bytes = || -> BTreeMap<String, Vec<u8>> {
        let all = everything(&tree).into_iter();
        all.map(|(path, entry)| (path, entry.3)).collect()
    };
    for before in [None, Some("not a marker\n")] {
        if let Some(text) = before {
            std::fs::write(&marker, text).unwrap();
        }
        let files = bytes();
        // Something else has the record's name.
        let said = refused(&|id| {
            std::fs::create_dir(registry.join(format!("{id}.json"))).unwrap();
        });
        assert!(said.contains("marker is as it was"), "{said}");
        assert_eq!(bytes(), files);
        for entry in std::fs::read_dir(&registry).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                std::fs::remove_dir(entry.path()).unwrap();
            }
        }
        assert_eq!(records(sb).len(), 1);
    }
    // No new file in it: denied, for an administrator too.
    let denied = std::cell::RefCell::new(None);
    let said = refused(&|_| {
        *denied.borrow_mut() = Some(Denied(&registry));
        run("icacls", &[&registry, &"/deny", &"*S-1-1-0:(WD)"]);
    });
    drop(denied);
    assert!(said.contains("the next `ws adopt` replaces it"), "{said}");
    assert_eq!(records(sb).len(), 1);
    let done = adopts(sb, path_text(&tree));
    assert_eq!(text(&done, &["action"]), "registered");
}

/// A program that has the old marker and never lets go: the command ends, and
/// says so.
#[test]
fn a_marker_that_is_never_let_go_does_not_hang() {
    let sb = Sandbox::new("marker-leased");
    let tree = sb.tree("alpha");
    write(&tree, MARKER, "old\n");
    let stuck = Holder::new(
        Hold::Lease(Lease::Batch, Break::Ignored),
        &tree.join(MARKER),
    );
    let env = [
        ("CHECKPOINT_ALLOW_TEST_HOOKS", "1"),
        ("CHECKPOINT_TEST_WAIT_LIMIT_MS", "1500"),
    ];
    let began = std::time::Instant::now();
    let out = sb.ckpt_env(&env, &["ws", "adopt", path_text(&tree), "--json"]);
    assert!(began.elapsed() < world::ENDS);
    assert_ne!(out.code, 0, "{}", out.stdout);
    assert!(records(&sb).is_empty());
    stuck.release();
    assert_eq!(std::fs::read_to_string(tree.join(MARKER)).unwrap(), "old\n");
    adopts(&sb, path_text(&tree));
}

/// Many at once, of one folder and of several: each folder is one workspace.
#[test]
fn adopts_at_the_same_time() {
    let sb = Sandbox::new("marker-race");
    let trees: Vec<PathBuf> = (0..3).map(|n| sb.tree(&format!("t{n}"))).collect();
    std::thread::scope(|scope| {
        for at in 0..9 {
            let (sb, tree) = (&sb, &trees[at % 3]);
            scope.spawn(move || {
                let given = match at / 3 {
                    0 => path_text(tree).to_string(),
                    1 => path_text(tree).to_uppercase(),
                    _ => path_text(tree).replace('\\', "/"),
                };
                adopts(sb, &given);
            });
        }
    });
    let all = records(&sb);
    assert_eq!(all.len(), 3);
    for row in &all {
        assert_eq!(text(row, &["health"]), "ok");
    }
}

/// What was looked at is what is registered: a folder that took its place
/// before the store was locked is refused and not written to, and so is one
/// that another workspace has meanwhile been made of or in.
#[test]
fn what_changes_between_the_look_and_the_lock() {
    let world = world::World::new("marker-swapped");
    let sb = &world.sb;
    let seam = checkpoint_format::seam::WS_ADOPT_PAUSE_POINTS[0];
    let tree = sb.tree("beta");
    let args = ["ws", "adopt", path_text(&tree), "--json"];
    let aside = sb.0.join("aside");
    let out = world.paused_command(&args, seam, &[], || {
        std::fs::rename(&tree, &aside).unwrap();
        write(&tree, "somebody.txt", "else\n");
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&json(&out), &["code"]), "ws/busy");
    assert!(!tree.join(MARKER).exists() && !aside.join(MARKER).exists());

    let inner = tree.join("inner");
    write(&inner, "a.txt", "a\n");
    let out = world.paused_command(&args, seam, &[], || {
        adopts(sb, path_text(&inner));
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&json(&out), &["code"]), "ws/contains-workspace");
    assert!(!tree.join(MARKER).exists());
    assert_eq!(records(sb).len(), 2);
}
