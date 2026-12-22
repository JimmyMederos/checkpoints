//! `ckpt protect`: every Git worktree of a project is known and saved, and
//! what is not is said (docs/HAZARDS.md H213, H214).
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_format::JsonValue;
use ws_sandbox::{get, git, json, path_with, text, unreadable, Out, Sandbox, BIN};

const MARKER: &str = ".checkpoint-workspace";

/// A Git repository, `app`, that ckpt knows nothing of, and a worktree of it
/// beside it, `one`, with an ignored `.env`.
struct World(Sandbox);

impl World {
    fn new(tag: &str) -> World {
        let world = World(Sandbox::bare(&format!("protect-{tag}")));
        let app = world.app();
        fs::create_dir_all(&app).unwrap();
        git(&app, &["init", "-q", "-b", "main"]);
        fs::write(app.join(".gitignore"), ".env\n").unwrap();
        fs::write(app.join("a.txt"), "a\n").unwrap();
        git(&app, &["add", "-A"]);
        git(&app, &["commit", "-q", "-m", "one"]);
        fs::write(app.join(".env"), "SECRET=app\n").unwrap();
        world.add("one");
        world
    }

    fn app(&self) -> PathBuf {
        self.0 .0.join("app")
    }

    fn at(&self, name: &str) -> PathBuf {
        self.0 .0.join(name)
    }

    fn store(&self) -> PathBuf {
        self.app().join(".checkpoints")
    }

    /// What an app does, without a word to ckpt.
    fn add(&self, name: &str) -> PathBuf {
        let tree = self.at(name);
        let args = ["worktree", "add", "-q", "--detach", tree.to_str().unwrap()];
        git(&self.app(), &args);
        fs::write(tree.join(".env"), format!("SECRET={name}\n")).unwrap();
        tree
    }

    fn remove(&self, name: &str) {
        let tree = self.at(name);
        git(&self.app(), &["worktree", "remove", tree.to_str().unwrap()]);
        assert!(!tree.exists());
    }

    fn ckpt_in(&self, dir: &Path, args: &[&str]) -> Out {
        let output = self.0.command(args).current_dir(dir).output().unwrap();
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    fn ckpt(&self, args: &[&str]) -> Out {
        self.ckpt_in(&self.app(), args)
    }

    /// `args` with `--json`, which ends with `code`.
    fn doc(&self, args: &[&str], code: i32) -> JsonValue {
        let out = self.ckpt(&[args, &["--json"]].concat());
        assert_eq!(out.code, code, "{args:?}: {}{}", out.stdout, out.stderr);
        json(&out)
    }

    fn set_up(&self) -> JsonValue {
        self.doc(&["protect"], 0)
    }

    fn run(&self, code: i32) -> JsonValue {
        self.doc(&["protect", "--run"], code)
    }

    fn status(&self, code: i32) -> JsonValue {
        self.doc(&["protect", "status"], code)
    }

    fn head_file(&self, id: &str, file: &str) -> String {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let into = self.at(&format!("back-{next}"));
        let out = self.ckpt(&["materialize", id, into.to_str().unwrap()]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        fs::read_to_string(into.join(file)).unwrap()
    }

    /// The states of the records, by id.
    fn states(&self) -> Vec<(String, String)> {
        let doc = self.doc(&["ws", "list"], 0);
        let all = get(&doc, &["workspaces"]).as_array().unwrap().iter();
        all.map(|w| {
            (
                text(w, &["workspace_id"]).into(),
                text(w, &["state"]).into(),
            )
        })
        .collect()
    }

    fn record_file(&self, id: &str) -> PathBuf {
        self.store().join("workspaces").join(format!("{id}.json"))
    }
}

/// The row of the worktree `name`.
fn row<'a>(doc: &'a JsonValue, name: &str) -> &'a JsonValue {
    let rows = get(doc, &["worktrees"]).as_array().unwrap();
    let is_it = |row: &&JsonValue| Path::new(text(row, &["path"])).ends_with(name);
    let found = rows.iter().find(is_it);
    found.unwrap_or_else(|| panic!("no row for {name}: {rows:?}"))
}

fn id(doc: &JsonValue, name: &str) -> String {
    text(row(doc, name), &["workspace_id"]).to_string()
}

fn state<'a>(doc: &'a JsonValue, name: &str) -> &'a str {
    text(row(doc, name), &["state"])
}

fn git_dir(tree: &Path) -> PathBuf {
    PathBuf::from(git(tree, &["rev-parse", "--absolute-git-dir"]).trim())
}

fn id_file(tree: &Path) -> Option<String> {
    let text = fs::read_to_string(git_dir(tree).join("ckpt-id")).ok()?;
    Some(text.lines().next()?.to_string())
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn one_command_sets_a_project_up_and_again_is_harmless() {
    let world = World::new("setup");
    fs::write(world.app().join("package.json"), "{}").unwrap();
    let out = world.ckpt(&["protect"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let (plan, done) = out.stdout.split_once("\n\n").unwrap();
    for said in [
        "make a store",
        ".ckptignore",
        "hide the store",
        ".env",
        "1 now",
    ] {
        assert!(plan.contains(said), "{said}: {plan}");
    }
    assert!(done.contains("1 worktree(s): 1 protected"), "{done}");
    assert_eq!(mode(&world.store()), 0o700);
    assert_eq!(world.head_file("main", ".env"), "SECRET=app\n");
    let status = world.status(0);
    let one = id(&status, "one");
    assert_eq!(world.head_file(&one, ".env"), "SECRET=one\n");
    // Git sees nothing of it, in either tree.
    let app = git(&world.app(), &["status", "--porcelain", "-uall"]);
    assert_eq!(app, "?? .ckptignore\n?? package.json\n");
    assert_eq!(
        git(&world.at("one"), &["status", "--porcelain", "-uall"]),
        ""
    );

    let before = world.states();
    let again = world.set_up();
    assert_eq!(get(&again, &["changes"]).as_array().unwrap().len(), 0);
    assert_eq!(get(&again, &["registered"]).as_int(), Some(0));
    assert_eq!(get(&again, &["saved"]).as_int(), Some(0));
    assert_eq!(world.states(), before);
}

#[test]
fn a_store_open_to_others_is_closed_unless_it_is_shared_on_purpose() {
    let world = World::new("mode");
    assert_eq!(world.ckpt(&["init"]).code, 0);
    set_mode(&world.store(), 0o755);
    let doc = world.set_up();
    assert_eq!(mode(&world.store()), 0o700);
    assert!(format!("{doc:?}").contains("chmod 0755"), "{doc:?}");
    for shared in [0o2775, 0o770] {
        set_mode(&world.store(), shared);
        let doc = world.set_up();
        assert_eq!(mode(&world.store()), shared);
        assert!(format!("{doc:?}").contains("shared on purpose"), "{doc:?}");
    }
    // A run changes nothing in how the project is set up.
    set_mode(&world.store(), 0o755);
    world.run(0);
    assert_eq!(mode(&world.store()), 0o755);
}

#[test]
fn what_is_not_a_project_folder_gets_no_store() {
    let world = World::new("where");
    let sub = world.app().join("sub");
    fs::create_dir(&sub).unwrap();
    let bare = world.at("bare.git");
    let app = world.app();
    git(
        &app,
        &["clone", "-q", "--bare", ".", bare.to_str().unwrap()],
    );
    let none = world.at("none");
    fs::create_dir(&none).unwrap();
    for (dir, code) in [
        (&sub, "protect/not-the-project"),
        (&world.at("one"), "protect/not-the-project"),
        (&bare, "protect/bare"),
        (&none, "protect/no-git"),
    ] {
        let out = world.ckpt_in(dir, &["protect"]);
        assert_eq!(out.code, 1, "{code}: {}", out.stdout);
        assert!(out.stderr.contains(code), "{code}: {}", out.stderr);
        assert!(!dir.join(".checkpoints").exists());
        assert!(!dir.join(MARKER).exists());
    }
    let home = Command::new(BIN)
        .arg("protect")
        .current_dir(&app)
        .env("HOME", &app)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&home.stderr).contains("protect/home"));
    assert!(!world.store().exists());
    let out = world.ckpt(&["protect", "--run"]);
    assert!(out.stderr.contains("protect/not-set-up"), "{}", out.stderr);
    // Without a save of the project, a run would start its line.
    assert_eq!(world.ckpt(&["init"]).code, 0);
    let out = world.ckpt(&["protect", "--run"]);
    assert!(out.stderr.contains("ws/no-project-head"), "{}", out.stderr);
    for args in [
        &["protect", "status", "--run"][..],
        &["protect", "--path", "x"],
        &["protect", "stop"],
    ] {
        assert_eq!(world.ckpt(args).code, 2, "{args:?}");
    }
}

#[test]
fn a_removed_worktree_comes_back_with_its_env() {
    let world = World::new("removed");
    let one = id(&world.set_up(), "one");
    world.remove("one");
    let run = world.run(0);
    assert_eq!(get(&run, &["worktrees"]).as_array().unwrap().len(), 0);
    let removed = &get(&run, &["removed"]).as_array().unwrap()[0];
    assert_eq!(text(removed, &["workspace", "workspace_id"]), one);
    assert_eq!(text(removed, &["workspace", "state"]), "removed");
    let command = get(removed, &["recover"]).as_array().unwrap()[0].clone();
    let command = command.as_str().unwrap();
    // Wherever the state is shown.
    let named = ["ws", "save", &one];
    for args in [&["protect", "status"][..], &["ws", "list", "--all"], &named] {
        let out = world.ckpt(args);
        let said = format!("{}{}", out.stdout, out.stderr);
        assert!(said.contains(command), "{args:?}: {said}");
    }
    let listed = world.doc(&["ws", "list"], 0);
    let listed = &get(&listed, &["workspaces"]).as_array().unwrap()[0];
    assert_eq!(text(listed, &["health"]), "removed");
    let recover = get(listed, &["recover"]).as_array().unwrap();
    assert_eq!(recover[0].as_str(), Some(command));

    let done = Command::new("sh")
        .args(["-c", command])
        .env("PATH", path_with(Path::new(BIN).parent().unwrap()))
        .output()
        .unwrap();
    assert!(done.status.success(), "{command}: {done:?}");
    let back = world.at("one-recovered");
    assert_eq!(
        fs::read_to_string(back.join(".env")).unwrap(),
        "SECRET=one\n"
    );
    // Said once by a run, and kept.
    let run = world.run(0);
    assert_eq!(get(&run, &["removed"]).as_array().unwrap().len(), 0);
    assert_eq!(world.states(), [(one, "removed".to_string())]);
}

/// HAZARDS H213.
#[test]
fn a_new_worktree_at_an_old_path_is_another_workspace() {
    let world = World::new("reused");
    let old = id(&world.set_up(), "one");
    world.remove("one");
    let tree = world.add("one");
    fs::write(tree.join(".env"), "SECRET=new\n").unwrap();
    // Not even `status` takes it for the old one.
    let before = world.status(1);
    assert_eq!(state(&before, "one"), "not_protected");

    let run = world.run(0);
    let new = id(&run, "one");
    assert_ne!(new, old);
    assert_eq!(id_file(&tree), Some(new.clone()));
    assert_eq!(world.head_file(&old, ".env"), "SECRET=one\n");
    assert_eq!(world.head_file(&new, ".env"), "SECRET=new\n");
    let states: std::collections::BTreeMap<_, _> = world.states().into_iter().collect();
    assert_eq!(states[&old], "removed");
    assert_eq!(states[&new], "ready");
}

/// As an older ckpt left them: a marker and a record, and no id anywhere.
fn forget_the_id(world: &World, id: &str, tree: &Path) {
    let file = world.record_file(id);
    let record = checkpoint_format::parse_json(&fs::read_to_string(&file).unwrap()).unwrap();
    let mut record = record.into_object().unwrap();
    record.remove("worktree");
    let text = checkpoint_format::canonical::stringify_json(&JsonValue::Object(record)).unwrap();
    fs::write(&file, text).unwrap();
    fs::remove_file(git_dir(tree).join("ckpt-id")).unwrap();
    assert!(tree.join(MARKER).exists());
}

#[test]
fn an_older_registration_gets_its_id_only_while_its_marker_is_there() {
    let world = World::new("older");
    let one = id(&world.set_up(), "one");
    let tree = world.at("one");
    world.doc(&["ws", "adopt", tree.to_str().unwrap()], 0);
    forget_the_id(&world, &one, &tree);
    let run = world.run(0);
    assert_eq!(id(&run, "one"), one, "the same workspace");
    assert_eq!(id_file(&tree), Some(one.clone()));

    // Another worktree at its path has no marker of it.
    forget_the_id(&world, &one, &tree);
    world.remove("one");
    world.add("one");
    let new = id(&world.run(0), "one");
    assert_ne!(new, one);
    assert_eq!(world.head_file(&one, ".env"), "SECRET=one\n");
}

#[test]
fn a_moved_worktree_goes_on_as_the_same_workspace() {
    let world = World::new("moved");
    let one = id(&world.set_up(), "one");
    let (from, to) = (world.at("one"), world.at("two"));
    let args = [
        "worktree",
        "move",
        from.to_str().unwrap(),
        to.to_str().unwrap(),
    ];
    git(&world.app(), &args);
    // The old path has another one by the time ckpt looks.
    world.add("one");
    let run = world.run(0);
    assert_eq!(id(&run, "two"), one);
    assert_ne!(id(&run, "one"), one);
    assert_eq!(get(&run, &["removed"]).as_array().unwrap().len(), 0);
    assert_eq!(text(row(&run, "two"), &["name"]), "one");
    assert_eq!(text(row(&run, "one"), &["name"]), "one-2");

    // Each at the path of the other.
    let new = id(&run, "one");
    for (from, to) in [("one", "aside"), ("two", "one"), ("aside", "two")] {
        let (from, to) = (world.at(from), world.at(to));
        let args = [
            "worktree",
            "move",
            from.to_str().unwrap(),
            to.to_str().unwrap(),
        ];
        git(&world.app(), &args);
    }
    let run = world.run(0);
    assert_eq!((id(&run, "one"), id(&run, "two")), (one.clone(), new));
    assert_eq!(world.head_file(&one, ".env"), "SECRET=one\n");
    assert!(world.states().iter().all(|(_, state)| state == "ready"));
}

#[test]
fn a_moved_older_registration_is_followed_before_its_old_path_is_looked_at() {
    let world = World::new("older-moved");
    let one = id(&world.set_up(), "one");
    let (from, to) = (world.at("one"), world.at("two"));
    world.doc(&["ws", "adopt", from.to_str().unwrap()], 0);
    forget_the_id(&world, &one, &from);
    let args = [
        "worktree",
        "move",
        from.to_str().unwrap(),
        to.to_str().unwrap(),
    ];
    git(&world.app(), &args);
    world.add("one");
    let run = world.run(0);
    assert_eq!(id(&run, "two"), one);
    assert_ne!(id(&run, "one"), one);
}

#[test]
fn a_folder_that_is_not_there_is_not_a_removed_worktree() {
    let world = World::new("absent");
    let two = world.add("two");
    let one = id(&world.set_up(), "one");
    git(
        &world.app(),
        &[
            "worktree",
            "lock",
            "--reason",
            "usb disk",
            two.to_str().unwrap(),
        ],
    );
    fs::rename(&two, world.at("away")).unwrap();
    fs::remove_dir_all(world.at("one")).unwrap();
    let run = world.run(1);
    for (name, said) in [("two", "usb disk"), ("one", "Git would prune it")] {
        assert_eq!(state(&run, name), "not_protected");
        let why = text(row(&run, name), &["reason"]);
        assert!(why.contains(said) && why.contains("not there"), "{why}");
    }
    assert!(world.states().iter().all(|(_, state)| state == "ready"));
    // Git lets go of the one that is not locked.
    git(&world.app(), &["worktree", "prune"]);
    let run = world.run(1);
    let removed = get(&run, &["removed"]).as_array().unwrap();
    assert_eq!(removed.len(), 1);
    assert_eq!(text(&removed[0], &["workspace", "workspace_id"]), one);
    fs::rename(world.at("away"), &two).unwrap();
    assert_eq!(state(&world.run(0), "two"), "protected");
}

#[test]
fn one_that_cannot_be_saved_stops_no_other_and_is_named() {
    let world = World::new("unreadable");
    let two = world.add("two");
    fs::write(two.join("locked"), "x").unwrap();
    let Some(guard) = unreadable(&two.join("locked")) else {
        return;
    };
    let doc = world.doc(&["protect"], 1);
    assert_eq!(state(&doc, "one"), "protected");
    assert_eq!(state(&doc, "two"), "not_protected");
    assert!(text(row(&doc, "two"), &["reason"]).contains("locked"));
    let out = world.ckpt(&["protect", "status"]);
    assert_eq!(out.code, 1);
    assert!(out.stdout.contains("NOT PROTECTED"), "{}", out.stdout);
    assert!(out.stdout.contains(two.to_str().unwrap()), "{}", out.stdout);
    drop(guard);
    assert_eq!(state(&world.run(0), "two"), "protected");
}

/// A file that ckpt put into a tree that Git is deleting would make Git fail.
#[test]
fn nothing_is_written_into_a_worktree_and_only_adopt_makes_it_reclaimable() {
    let world = World::new("untouched");
    let tree = world.at("one");
    let looked = |dir: &Path| {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        names.sort();
        (names, fs::metadata(dir).unwrap().modified().unwrap())
    };
    let before = looked(&tree);
    let exclude = world.app().join(".git/info/exclude");
    world.set_up();
    world.run(0);
    assert_eq!(looked(&tree), before);
    let excluded = fs::read_to_string(&exclude).unwrap();
    assert!(!excluded.contains(MARKER), "{excluded}");
    // It is listed, compared and saved as any other.
    let list = world.doc(&["ws", "list", "--status"], 0);
    let listed = &get(&list, &["workspaces"]).as_array().unwrap()[0];
    assert_eq!(text(listed, &["health"]), "ok");
    assert_eq!(text(listed, &["live", "marker"]), "by_id");
    assert_eq!(world.ckpt(&["ws", "save", "one"]).code, 0);
    let at = tree.to_str().unwrap();
    let store = world.store();
    let status = ["ws", "status", at, "--store", store.to_str().unwrap()];
    assert_eq!(world.ckpt(&status).code, 0);
    // What deletes a tree wants the marker, which a person puts there.
    let reclaim = ["ws", "reclaim", "one", "--yes", "--keep-branch"];
    let out = world.ckpt(&reclaim);
    assert!(out.stderr.contains("ws/marker-missing"), "{}", out.stderr);
    assert_eq!(looked(&tree), before);
    let one = id(&world.status(0), "one");
    let out = world.doc(&["ws", "adopt", at], 0);
    assert_eq!(text(&out, &["workspace", "workspace_id"]), one);
    assert!(tree.join(MARKER).exists());
    assert_eq!(id(&world.run(0), "one"), one);
}

#[test]
fn a_change_is_saved_and_a_look_at_one_worktree_leaves_the_others() {
    let world = World::new("path");
    let two = world.add("two");
    world.set_up();
    fs::write(world.at("one").join("new"), "1").unwrap();
    fs::write(two.join("new"), "2").unwrap();
    let doc = world.doc(&["protect", "--run", "--path", two.to_str().unwrap()], 0);
    assert_eq!(get(&doc, &["worktrees"]).as_array().unwrap().len(), 1);
    assert_eq!(get(&doc, &["saved"]).as_int(), Some(1));
    let run = world.run(0);
    assert_eq!(get(&run, &["saved"]).as_int(), Some(1), "that of `one`");
    assert_eq!(world.head_file(&id(&run, "one"), "new"), "1");
    // From inside a worktree the store is found too.
    assert_eq!(world.ckpt_in(&two, &["protect", "status"]).code, 0);
    let out = world.ckpt(&["protect", "--run", "--path", "."]);
    assert!(out.stderr.contains("protect/no-worktree"), "{}", out.stderr);
}

#[test]
fn status_calls_nothing_protected_that_it_does_not_know() {
    let world = World::new("status");
    world.set_up();
    let file = world.store().join("workspaces/protect.json");
    let good = fs::read_to_string(&file).unwrap();
    let doc = world.status(0);
    let checked = text(row(&doc, "one"), &["checked_at"]).to_string();
    let spoiled = [
        None,
        Some(String::new()),
        Some(good.replace("\"schema\":1", "\"schema\":2")),
        Some(good.replace(&checked, "2026-01-01T00:00:00.000Z")),
        Some(good.replace(&checked, "2999-01-01T00:00:00.000Z")),
    ];
    for text_now in spoiled {
        match &text_now {
            None => fs::remove_file(&file).unwrap(),
            Some(text_now) => {
                assert_ne!(text_now, &good);
                fs::write(&file, text_now).unwrap();
            }
        }
        let doc = world.status(1);
        assert_eq!(state(&doc, "one"), "not_protected", "{text_now:?}");
        assert!(!text(row(&doc, "one"), &["reason"]).is_empty());
    }
    // And a run mends it.
    world.run(0);
    world.status(0);
    // A worktree that no run has seen.
    world.add("two");
    let doc = world.status(1);
    assert_eq!(state(&doc, "two"), "not_protected");
    assert_eq!(state(&doc, "one"), "protected");
}

#[test]
fn a_commit_that_no_ref_has_is_said() {
    let world = World::new("detached");
    let doc = world.set_up();
    assert_eq!(
        get(row(&doc, "one"), &["commit_held"]).as_bool(),
        Some(true)
    );
    let tree = world.at("one");
    fs::write(tree.join("b"), "b").unwrap();
    git(&tree, &["add", "b"]);
    git(&tree, &["commit", "-q", "-m", "loose"]);
    let commit = git(&tree, &["rev-parse", "HEAD"]).trim().to_string();
    let out = world.ckpt(&["protect", "status"]);
    let branch = format!("branch kept-{0} {0}", &commit[..12]);
    assert!(out.stdout.contains(&branch), "{}", out.stdout);
    git(&world.app(), &["branch", "kept", &commit]);
    let out = world.ckpt(&["protect", "status"]);
    assert!(!out.stdout.contains("no branch"), "{}", out.stdout);
}

#[test]
fn a_workspace_of_ckpts_own_is_in_the_list_once_and_a_released_one_is_left() {
    let world = World::new("own");
    world.set_up();
    let made = world.doc(&["ws", "new", "mine"], 0);
    let mine = text(&made, &["workspace", "workspace_id"]).to_string();
    let tree = PathBuf::from(text(&made, &["workspace", "path"]));
    let run = world.run(0);
    assert_eq!(get(&run, &["registered"]).as_int(), Some(0));
    let name = tree.file_name().unwrap().to_str().unwrap();
    assert_eq!(id(&run, name), mine);
    assert_eq!(id_file(&tree), Some(mine.clone()));
    assert_eq!(world.states().len(), 2);

    assert_eq!(world.ckpt(&["ws", "release", "mine"]).code, 0);
    fs::write(tree.join("late"), "x").unwrap();
    let run = world.run(0);
    assert_eq!(state(&run, name), "left_alone");
    assert_eq!(get(&run, &["saved"]).as_int(), Some(0));
    assert_eq!(world.ckpt(&["ws", "release", "mine", "--undo"]).code, 0);
    assert_eq!(state(&world.status(1), name), "not_protected");
    assert_eq!(state(&world.run(0), name), "protected");
}

#[test]
fn a_restored_workspace_is_the_same_one_in_its_new_worktree() {
    let world = World::new("restored");
    world.set_up();
    let made = world.doc(&["ws", "new", "mine"], 0);
    let mine = text(&made, &["workspace", "workspace_id"]).to_string();
    let tree = PathBuf::from(text(&made, &["workspace", "path"]));
    let name = tree.file_name().unwrap().to_str().unwrap();
    world.run(0);
    fs::write(tree.join(".env"), "SECRET=mine\n").unwrap();
    let reclaim = ["ws", "reclaim", "mine", "--yes", "--keep-branch"];
    let out = world.ckpt(&reclaim);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    // Reclaimed, not removed: the existing rules have it.
    let run = world.run(0);
    assert_eq!(get(&run, &["removed"]).as_array().unwrap().len(), 0);
    let out = world.ckpt(&["ws", "restore", "mine", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(id_file(&tree), None);
    let run = world.run(0);
    assert_eq!(id(&run, name), mine);
    assert_eq!(id_file(&tree), Some(mine));
    assert_eq!(get(&run, &["registered"]).as_int(), Some(0));
}

#[test]
fn a_damaged_record_costs_no_worktree_its_save() {
    let world = World::new("damaged");
    let one = id(&world.set_up(), "one");
    fs::write(world.record_file(&one), "{").unwrap();
    fs::write(world.at("one").join("new"), "1").unwrap();
    let out = world.ckpt(&["protect", "--run", "--json"]);
    let doc = json(&out);
    let now = row(&doc, "one");
    if out.code == 0 {
        assert_eq!(world.head_file(text(now, &["workspace_id"]), "new"), "1");
    } else {
        assert_eq!(text(now, &["state"]), "not_protected");
    }
    assert_eq!(fs::read_to_string(world.record_file(&one)).unwrap(), "{");
}
