//! Who else has the folder: another store that adopts it at the same time,
//! another workspace by a path that no longer is its own, a record that nobody
//! can read, Git, and Windows's other accounts.

use super::holder::{Break, Hold, Holder, Lease};
use super::world::World;
use super::*;
use checkpoint_format::seam::WS_ADOPT_PAUSE_POINTS;
use std::time::{Duration, Instant};

/// Rename `from`, for a moment also again: a virus scanner may have just opened
/// what was written.
fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> std::io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match std::fs::rename(&from, &to) {
            Err(err)
                if err.kind() == std::io::ErrorKind::PermissionDenied
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            done => return done,
        }
    }
}

const CLAIMED: usize = 1;
const MARKED: usize = 2;

fn code(out: &Out) -> String {
    text(&json(out), &["code"]).to_string()
}

fn message(out: &Out) -> String {
    text(&json(out), &["message"]).to_string()
}

/// The workspaces of `sb`'s store whose path is `tree`.
fn of(sb: &Sandbox, tree: &Path) -> Vec<JsonValue> {
    let mut all = records(sb);
    all.retain(|row| text(row, &["path"]) == path_text(tree));
    all
}

/// `tree` is the workspace of `sb`, whole.
fn has(sb: &Sandbox, tree: &Path) {
    let rows = of(sb, tree);
    assert_eq!(rows.len(), 1);
    assert_eq!(text(&rows[0], &["health"]), "ok");
}

/// Two stores and one folder: whichever is first, at most one gets it, and the
/// other says so and has no record.
#[test]
fn two_stores_that_adopt_one_folder_at_once() {
    let (one, two) = (World::new("claim-one"), World::new("claim-two"));
    let tree = one.sb.tree("shared");
    let marker = tree.join(MARKER);
    let args = ["ws", "adopt", path_text(&tree), "--json"];
    let clear = || {
        for world in [&one, &two] {
            for row in of(&world.sb, &tree) {
                let file = format!("{}.json", text(&row, &["workspace_id"]));
                std::fs::remove_file(world.sb.store().join("workspaces").join(file)).unwrap();
            }
        }
        let _ = std::fs::remove_file(&marker);
    };

    // Both found the folder free; the second is done before the first marks it.
    for before in [None, Some("not a marker\n")] {
        if let Some(text) = before {
            std::fs::write(&marker, text).unwrap();
        }
        let out = one.paused_command(&args, WS_ADOPT_PAUSE_POINTS[CLAIMED], &[], || {
            adopts(&two.sb, path_text(&tree));
        });
        assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
        assert_eq!(code(&out), "ws/busy");
        assert!(of(&one.sb, &tree).is_empty());
        has(&two.sb, &tree);
        clear();
    }

    // The first has marked it and not recorded it: to the second that is the
    // marker of nobody, and it takes the folder. The first sees it.
    let out = one.paused_command(&args, WS_ADOPT_PAUSE_POINTS[MARKED], &[], || {
        adopts(&two.sb, path_text(&tree));
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(code(&out), "ws/busy");
    assert!(message(&out).contains("Nothing was registered"));
    assert!(of(&one.sb, &tree).is_empty());
    has(&two.sb, &tree);
    clear();

    // The same, and the first records it after the second has read its marker:
    // the second puts that marker back.
    let (marked, wait_marked) = std::sync::mpsc::channel();
    let (go, wait_go) = std::sync::mpsc::channel();
    let (first, second) = std::thread::scope(|scope| {
        let (one, args) = (&one, &args);
        let first = scope.spawn(move || {
            one.paused_command(args, WS_ADOPT_PAUSE_POINTS[MARKED], &[], || {
                marked.send(()).unwrap();
                let _ = wait_go.recv_timeout(world::ENDS);
            })
        });
        wait_marked.recv_timeout(world::ENDS).unwrap();
        let mut done = None;
        let second = two.paused_command(args, WS_ADOPT_PAUSE_POINTS[CLAIMED], &[], || {
            go.send(()).unwrap();
            done = Some(first.join().unwrap());
        });
        (done.unwrap(), second)
    });
    assert_eq!(first.code, 0, "{}{}", first.stdout, first.stderr);
    assert_eq!(second.code, 1, "{}{}", second.stdout, second.stderr);
    assert_eq!(code(&second), "ws/other-store");
    assert!(of(&two.sb, &tree).is_empty());
    has(&one.sb, &tree);
}

/// What is in the marker's place now is not what was read: it stays.
#[test]
fn a_marker_that_changes_before_it_is_replaced_is_kept() {
    let world = World::new("claim-changed");
    let tree = world.sb.tree("beta");
    let marker = tree.join(MARKER);
    let args = ["ws", "adopt", path_text(&tree), "--json"];
    for before in [None, Some("one\n")] {
        match before {
            Some(text) => std::fs::write(&marker, text).unwrap(),
            None => assert!(!marker.exists()),
        }
        let out = world.paused_command(&args, WS_ADOPT_PAUSE_POINTS[CLAIMED], &[], || {
            std::fs::write(&marker, "somebody's\n").unwrap();
        });
        assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
        assert_eq!(code(&out), "ws/busy");
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "somebody's\n");
        assert!(of(&world.sb, &tree).is_empty());
        std::fs::remove_file(&marker).unwrap();
    }
}

/// The folder was moved while the command ran, and a link to it left at its
/// path: the same folder answers there, and the path is not its own.
#[test]
fn a_link_put_in_the_folders_place_is_not_registered() {
    let world = World::new("claim-link");
    let sb = &world.sb;
    let tree = sb.tree("beta");
    let moved = sb.0.join("moved");
    let args = ["ws", "adopt", path_text(&tree), "--json"];
    for seam in WS_ADOPT_PAUSE_POINTS {
        let mut before = BTreeMap::new();
        let out = world.paused_command(&args, seam, &[], || {
            rename(&tree, &moved).unwrap();
            ws_sandbox::link_dir(&moved, &tree);
            before = seen(&moved);
        });
        // Nobody can move a folder that is held open, or it is seen after.
        assert_eq!(out.code, 1, "{seam}: {}{}", out.stdout, out.stderr);
        assert_eq!(code(&out), "ws/busy", "{seam}");
        assert!(!moved.join(MARKER).exists(), "{seam}");
        if *seam == WS_ADOPT_PAUSE_POINTS[0] {
            // Seen under the lock, before anything was written.
            unchanged(&seen(&moved), &before);
        }
        assert_eq!(records(sb).len(), 1, "{seam}");
        ws_sandbox::unlink_dir(&tree);
        rename(&moved, &tree).unwrap();
    }
    adopts(sb, path_text(&tree));
}

/// A folder above a workspace was moved and a link left in its place. The
/// registry has the old path, and knows the folder by the new one all the same:
/// it, what holds it, what it holds, whatever state it is in.
#[test]
fn a_workspace_is_known_by_where_its_recorded_path_leads() {
    let world = World::new("claim-led");
    let sb = &world.sb;
    let (old, new) = (sb.0.join("old"), sb.0.join("new"));
    let tree = old.join("alpha");
    write(&tree, "src/lib.rs", "a\n");
    let id = sb.adopt(&tree);
    rename(&old, &new).unwrap();
    ws_sandbox::link_dir(&new, &old);
    let now = new.join("alpha");
    // Nothing in the folder says whose it is.
    let marker = std::fs::read(now.join(MARKER)).unwrap();
    std::fs::remove_file(now.join(MARKER)).unwrap();
    let refused = |tree: &Path, want: &str| {
        let before = seen(tree);
        let out = adopt(sb, path_text(tree), &[]);
        assert_eq!(out.code, 1, "{tree:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(code(&out), want, "{tree:?}: {}", out.stdout);
        unchanged(&seen(tree), &before);
    };
    refused(&new, "ws/contains-workspace");
    refused(&now.join("src"), "ws/inside-workspace");
    std::fs::write(now.join(MARKER), &marker).unwrap();

    // A reclaim of it that stopped, with the old path in its record.
    ws_sandbox::unlink_dir(&old);
    rename(&new, &old).unwrap();
    let seam = "ws-reclaim:intent-recorded-tree-in-place";
    let out = sb.ckpt_crash(seam, &["ws", "reclaim", &id, "--yes"]);
    assert!(out.stdout.contains(seam), "{}{}", out.stdout, out.stderr);
    rename(&old, &new).unwrap();
    ws_sandbox::link_dir(&new, &old);
    std::fs::remove_file(now.join(MARKER)).unwrap();
    refused(&now, "ws/reclaiming");
    refused(&now.join("src"), "ws/reclaiming");
    ws_sandbox::unlink_dir(&old);
}

/// The marker of a ready workspace in another folder says that it was moved or
/// copied there. It does not say that the folder may hold the workspace, or lie
/// in it: followed to `outer`, a reclaim would delete all of that.
#[test]
fn a_copied_marker_makes_no_workspace_around_or_inside_another() {
    let sb = Sandbox::new("claim-nested");
    let outer = sb.ws_dir().join("outer");
    let tree = outer.join("w1");
    write(&tree, "src/lib.rs", "a\n");
    write(&outer, "beside/b.txt", "somebody's\n");
    let id = sb.adopt(&tree);
    let record = sb.record(&id);
    let own = tree.join(MARKER);
    let refused = |folder: &Path, want: &str| {
        let before = seen(folder);
        let out = adopt(&sb, path_text(folder), &[]);
        assert_eq!(out.code, 1, "{folder:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(code(&out), want, "{folder:?}: {}", out.stdout);
        unchanged(&seen(folder), &before);
        assert_eq!(sb.record(&id), record, "{folder:?}");
        assert_eq!(records(&sb).len(), 1, "{folder:?}");
    };
    // With its own marker in place, and without.
    for lost in [false, true] {
        let inner = tree.join("src").join(MARKER);
        std::fs::copy(&own, &inner).unwrap();
        if lost {
            std::fs::remove_file(&own).unwrap();
        }
        refused(&tree.join("src"), "ws/inside-workspace");
        rename(&inner, outer.join(MARKER)).unwrap();
        refused(&outer, "ws/contains-workspace");
        if lost {
            rename(outer.join(MARKER), &own).unwrap();
        } else {
            std::fs::remove_file(outer.join(MARKER)).unwrap();
        }
    }
}

/// A workspace that was moved is followed: out of a folder that is nobody's,
/// into another, and up to where the folder was that held it.
#[test]
fn a_workspace_that_was_moved_is_followed() {
    let sb = Sandbox::new("claim-moved");
    let other = sb.tree("other");
    sb.adopt(&other);
    let outer = sb.ws_dir().join("outer");
    let mut tree = outer.join("w1");
    write(&tree, "src/lib.rs", "a\n");
    let id = sb.adopt(&tree);
    let into = sb.ws_dir().join("into");
    std::fs::create_dir(&into).unwrap();
    let aside = sb.0.join("aside");
    for to in [sb.ws_dir().join("out"), into.join("w1"), into.clone()] {
        rename(&tree, &aside).unwrap();
        if to == into {
            std::fs::remove_dir(&into).unwrap();
        }
        rename(&aside, &to).unwrap();
        let done = adopts(&sb, path_text(&to));
        assert_eq!(text(&done, &["action"]), "moved", "{to:?}");
        assert_eq!(text(&done, &["workspace", "workspace_id"]), id);
        assert_eq!(text(&sb.record(&id), &["path"]), path_text(&to));
        has(&sb, &to);
        tree = to;
    }
    // But not into another workspace.
    let inner = other.join("w1");
    rename(&tree, &inner).unwrap();
    let out = adopt(&sb, path_text(&inner), &[]);
    assert_eq!(code(&out), "ws/inside-workspace", "{}", out.stdout);
}

/// A program that holds the marker of some other workspace is not waited for,
/// with the store's lock held: that marker says nothing about this folder.
#[test]
fn the_marker_of_an_unrelated_workspace_is_not_read() {
    let sb = Sandbox::new("claim-unrelated");
    let (other, tree) = (sb.tree("other"), sb.tree("alpha"));
    sb.adopt(&other);
    let hold = Hold::Lease(Lease::Batch, Break::Ignored);
    let holder = Holder::new(hold, &other.join(MARKER));
    let wait = Duration::from_secs(20);
    let limit = wait.as_millis().to_string();
    let begun = Instant::now();
    let out = sb.ckpt_env(
        &[
            ("CHECKPOINT_ALLOW_TEST_HOOKS", "1"),
            ("CHECKPOINT_TEST_WAIT_LIMIT_MS", &limit),
        ],
        &["ws", "adopt", path_text(&tree), "--json"],
    );
    let took = begun.elapsed();
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(took < wait, "{took:?}");
    drop(holder);
}

/// A workspace whose own path is followed is written to only where it has to
/// be, and put back when its record cannot be.
#[test]
fn a_workspace_that_is_followed_keeps_its_marker() {
    let world = World::new("claim-follow");
    let sb = &world.sb;
    let (old, new) = (sb.0.join("old"), sb.0.join("new"));
    let tree = old.join("beta");
    write(&tree, "a.txt", "a\n");
    let id = sb.adopt(&tree);
    rename(&old, &new).unwrap();
    ws_sandbox::link_dir(&new, &old);
    let now = new.join("beta");
    let record = sb.record(&id);

    // No marker, and no record can be written: there is no marker after.
    let aside = sb.0.join("aside");
    rename(now.join(MARKER), &aside).unwrap();
    let file = sb.store().join("workspaces").join(format!("{id}.json"));
    let args = ["ws", "adopt", path_text(&now), "--json"];
    let out = world.paused_command(&args, WS_ADOPT_PAUSE_POINTS[CLAIMED], &[], || {
        run("attrib", &[&"+R", &file]);
    });
    run("attrib", &[&"-R", &file]);
    assert_ne!(out.code, 0, "{}", out.stdout);
    assert!(
        message(&out).contains("marker is as it was"),
        "{}",
        out.stdout
    );
    assert!(!now.join(MARKER).exists(), "{}", out.stdout);
    assert_eq!(sb.record(&id), record);

    // With it, only the record changes.
    rename(&aside, now.join(MARKER)).unwrap();
    let before = seen(&now);
    let done = adopts(sb, path_text(&now));
    assert_eq!(text(&done, &["action"]), "moved");
    assert_eq!(text(&done, &["workspace", "workspace_id"]), id);
    unchanged(&seen(&now), &before);
    assert_eq!(text(&sb.record(&id), &["path"]), path_text(&now));
    ws_sandbox::unlink_dir(&old);
}

/// A record that cannot be read may be of this folder, of one above it or of
/// one in it. A workspace that is itself in order is not held up by it.
#[test]
fn a_damaged_record_may_be_of_any_folder() {
    let sb = Sandbox::new("claim-damaged");
    let (known, tree) = (sb.tree("known"), sb.tree("alpha"));
    sb.adopt(&known);
    let file = sb.store().join("workspaces").join("ws-0badc0de.json");
    std::fs::write(&file, "{ torn").unwrap();
    let (before, stored_before) = (seen(&tree), stored(&sb));
    let out = adopt(&sb, path_text(&tree), &[]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert_eq!(code(&out), "ws/cannot-tell");
    let said = message(&out);
    assert!(
        said.contains(path_text(&file)) && said.contains("move it out of that folder"),
        "{said}"
    );
    unchanged(&seen(&tree), &before);
    assert_eq!(stored(&sb), stored_before);
    let same = adopts(&sb, path_text(&known));
    assert_eq!(text(&same, &["action"]), "already_registered");
    // As it says.
    rename(&file, sb.0.join("aside.json")).unwrap();
    adopts(&sb, path_text(&tree));
}

/// The project is known by its store also before anything was saved: by the
/// folder the store is in, whatever the case of its name, or by what the
/// store's configuration says. When nothing says it, nobody can tell.
#[test]
fn a_project_that_was_never_saved() {
    let sb = Sandbox::bare("claim-unsaved");
    rename(sb.store(), sb.project().join("aside")).unwrap();
    rename(
        sb.project().join("aside"),
        sb.project().join(".CHECKPOINTS"),
    )
    .unwrap();
    let out = adopt(&sb, path_text(&sb.project()), &[]);
    assert_eq!(code(&out), "ws/adopt-project-root", "{}", out.stdout);

    let project = sb.0.join("holds").join("the-project");
    write(&project, "part/a.txt", "a\n");
    let store = sb.0.join("stores").join("demo");
    let named = path_text(&store);
    let out = sb.ckpt(&["init", "--project", "demo", "--store", named]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let before = seen(&project);
    let out = adopt(&sb, path_text(&project), &["--store", named]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert_eq!(code(&out), "ws/cannot-tell");
    let said = message(&out);
    assert!(
        said.contains("save it first") && said.contains(named),
        "{said}"
    );
    unchanged(&seen(&project), &before);
    // Saved, it is known, and a folder that is not it is adopted.
    let args = ["save", "--root", path_text(&project), "--store", named];
    let out = sb.ckpt(&args);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let out = adopt(&sb, path_text(&project), &["--store", named]);
    assert_eq!(code(&out), "ws/adopt-project-root", "{}", out.stdout);
    let tree = sb.tree("alpha");
    let out = adopt(&sb, path_text(&tree), &["--store", named]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);

    // One whose configuration has the identity of the folder, as a program that
    // uses the library may write it.
    let store = sb.0.join("stores").join("stamped");
    let root = checkpoint_capture::root_identity(&project);
    checkpoint_store::init_store(&store, "demo", &root, || 1_700_000_000_000).unwrap();
    for (tree, want) in [
        (project.clone(), "ws/adopt-project-root"),
        (project.join("part"), "ws/adopt-project-folder"),
    ] {
        let out = adopt(&sb, path_text(&tree), &["--store", path_text(&store)]);
        assert_eq!(code(&out), want, "{}", out.stdout);
    }
}

/// A submodule is a part of the working tree above it, wherever its history is.
/// A clone or a worktree in an ignored folder of that tree is not.
#[test]
fn a_submodule_and_what_only_lies_in_a_working_tree() {
    let sb = Sandbox::new("claim-submodule");
    let project = sb.project();
    let library = sb.0.join("library");
    write(&library, "lib.txt", "theirs\n");
    for at in [&library, &project] {
        git(at, &["init", "-q", "-b", "main"]);
        git(at, &["add", "-A", "--", ":!.checkpoints"]);
        git(at, &["commit", "-q", "-m", "one"]);
    }
    let from = path_text(&library).replace('\\', "/");
    let allow = "protocol.file.allow=always";
    let add = ["-c", allow, "submodule", "add", "-q", &from, "deps/lib"];
    git(&project, &add);
    let module = project.join("deps").join("lib");
    let before = seen(&module);
    let out = adopt(&sb, path_text(&module), &[]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(code(&out), "ws/adopt-submodule", "{}", out.stdout);
    assert!(message(&out).contains("project"), "{}", out.stdout);
    unchanged(&seen(&module), &before);
    assert!(records(&sb).is_empty());

    write(&project, ".gitignore", "trees/\n");
    git(&project, &["clone", "-q", &from, "trees/clone"]);
    git(
        &project,
        &["worktree", "add", "-q", "trees/tree", "-b", "side"],
    );
    for name in ["clone", "tree"] {
        let done = adopts(&sb, path_text(&project.join("trees").join(name)));
        assert_eq!(text(&done, &["action"]), "registered", "{name}");
        assert_eq!(get(&done, &["git_excluded"]).as_bool(), Some(true));
    }
}

/// Every account of the computer may change a folder of a second drive as
/// Windows makes one. It is adopted, and the user is told.
#[test]
fn who_else_may_change_the_files_is_told() {
    let sb = Sandbox::new("claim-access");
    let tree = sb.tree("alpha");
    // As nothing above it has it: this user and the system alone.
    let me = run("whoami", &[]);
    let grant = format!("{}:(OI)(CI)(F)", me.trim());
    run(
        "icacls",
        &[
            &tree,
            &"/inheritance:r",
            &"/grant:r",
            &grant,
            &"*S-1-5-18:(OI)(CI)(F)",
        ],
    );
    let accounts = |doc: &JsonValue| get(doc, &["changeable_by", "accounts"]).clone();
    let alone = adopts(&sb, path_text(&tree));
    assert_eq!(accounts(&alone), JsonValue::Array(Vec::new()));
    let said = sb.ckpt(&["ws", "adopt", path_text(&tree)]).stdout;
    assert!(!said.contains("other accounts"), "{said}");

    run("icacls", &[&tree, &"/grant", &"*S-1-5-11:(OI)(CI)(M)"]);
    let told = adopts(&sb, path_text(&tree));
    let who = accounts(&told);
    assert_eq!(who.as_array().unwrap().len(), 1, "{told:?}");
    assert!(who.as_array().unwrap()[0]
        .as_str()
        .unwrap()
        .contains("S-1-5-11"));
    let said = sb.ckpt(&["ws", "adopt", path_text(&tree)]).stdout;
    let command = text(&told, &["changeable_by", "command"]);
    assert!(
        said.contains("other accounts may change the files in it")
            && said.contains(&format!("`{command}`")),
        "{said}"
    );
    let shown = shell::pasted(&sb.0, command);
    assert_eq!(shown.code, 0, "{}{}", shown.stdout, shown.stderr);
}

/// A stale reclaim that stopped before it deleted anything is not finished with
/// `--yes`: the commands given are the ones that work.
#[test]
fn a_stale_reclaim_that_stopped_is_continued_as_one() {
    let world = World::new("claim-stale");
    let sb = &world.sb;
    let seam = "ws-reclaim:intent-recorded-tree-in-place";
    let args = ["ws", "reclaim", "--stale", "--yes", "--idle", "0s"];
    let out = sb.ckpt_crash(seam, &args);
    assert!(out.stdout.contains(seam), "{}{}", out.stdout, out.stderr);
    assert_eq!(world.state(), "reclaiming");
    let out = adopt(sb, path_text(&world.tree), &[]);
    assert_eq!(code(&out), "ws/reclaiming", "{}", out.stdout);
    let said = message(&out);
    // `ws reclaim alpha --yes` would refuse `ws/quarantined`.
    let acts = shell::advised(&said, "--yes");
    assert!(acts.len() == 1 && acts[0].contains("--stale"), "{said}");
    let back = shell::advised(&said, "--move-back");
    assert_eq!(back.len(), 1, "{said}");
    let out = shell::pasted(&sb.0, back[0]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(world.state(), "ready");
}
