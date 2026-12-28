//! `ckpt protect`: every Git worktree of a project is known and saved, and
//! what is not is said (docs/HAZARDS.md H213, H214).
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

#[path = "protect/automatic.rs"]
mod automatic;
#[path = "protect/expiry.rs"]
mod expiry;
#[path = "protect/ignore_policy.rs"]
mod ignore_policy;
#[path = "protect/timer.rs"]
mod timer;
#[path = "protect/trust.rs"]
mod trust;
#[path = "protect/upgrade.rs"]
mod upgrade;
#[path = "protect/verification.rs"]
mod verification;
#[path = "protect/whose.rs"]
mod whose;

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
        // What a test wrote just before is not of the time of the look.
        std::thread::sleep(std::time::Duration::from_millis(30));
        let output = self.command(args).current_dir(dir).output().unwrap();
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// `args`, for which this machine's own systemd is out of reach (`timer.rs`).
    fn command(&self, args: &[&str]) -> Command {
        let mut command = self.0.command(args);
        timer::away_from_systemd(self, &mut command);
        command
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
    // Maven leaves no mark in its `target/`: only a `.ckptignore` can name it.
    fs::write(world.app().join("pom.xml"), "").unwrap();
    let out = world.ckpt(&["protect"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let (plan, done) = out.stdout.split_once("\n\n").unwrap();
    for said in ["make a store", "hide the store", ".env", "1 now"] {
        assert!(plan.contains(said), "{said}: {plan}");
    }
    assert!(done.contains("1 worktree(s): 1 up to date"), "{done}");
    assert!(done.contains("ckpt protect --auto"), "{done}");
    assert!(!world.app().join(".ckptignore").exists());
    assert!(done.contains("/target/"), "{done}");
    let run = world.ckpt(&["protect", "--run"]).stdout;
    assert!(!run.contains("--auto"), "{run}");
    assert_eq!(mode(&world.store()), 0o700);
    assert_eq!(world.head_file("main", ".env"), "SECRET=app\n");
    let status = world.status(0);
    let one = id(&status, "one");
    assert_eq!(world.head_file(&one, ".env"), "SECRET=one\n");
    // Git sees nothing of it, in either tree.
    let app = git(&world.app(), &["status", "--porcelain", "-uall"]);
    assert_eq!(app, "?? pom.xml\n");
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

/// A store that is there is its owner's to open and close.
#[test]
fn a_new_store_is_private_and_an_open_one_is_only_named() {
    let world = World::new("open");
    // Whatever the shell says that new folders are.
    let script = format!("umask 0; exec '{BIN}' protect");
    let command = world.command(&[]);
    let mut shell = Command::new("sh");
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => shell.env(key, value),
            None => shell.env_remove(key),
        };
    }
    let out = shell.args(["-c", &script]).current_dir(world.app());
    let out = out.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(mode(&world.store()), 0o700);
    for open in [0o755, 0o750, 0o2770] {
        set_mode(&world.store(), open);
        let out = world.ckpt(&["protect"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert!(out.stdout.contains("chmod go-rwx"), "{}", out.stdout);
        assert_eq!(mode(&world.store()), open);
    }
    set_mode(&world.store(), 0o700);
    assert!(!world.ckpt(&["protect"]).stdout.contains("chmod"));
}

/// Stopped just when it had made the folder of the store.
#[test]
fn an_empty_store_folder_is_no_store_yet() {
    let world = World::new("half-store");
    fs::create_dir(world.store()).unwrap();
    set_mode(&world.store(), 0o700);
    let out = world.ckpt(&["protect", "status"]);
    assert!(out.stderr.contains("protect/not-set-up"), "{}", out.stderr);
    assert_eq!(state(&world.set_up(), "one"), "protected");
}

#[test]
fn a_store_that_does_not_say_which_project_it_is_for_is_refused_at_once() {
    let world = World::new("elsewhere");
    let other = world.at("elsewhere");
    fs::create_dir(&other).unwrap();
    for store in [other.join("mine"), other.join(".checkpoints")] {
        let out = world.ckpt(&["protect", "--store", store.to_str().unwrap()]);
        let refused = out.stderr.contains("protect/store-elsewhere");
        assert!(refused, "{}{}", out.stdout, out.stderr);
        assert!(!store.exists() && !world.store().exists());
    }
    let own = world.store();
    let own = ["protect", "--store", own.to_str().unwrap()];
    for _ in 0..2 {
        assert_eq!(world.ckpt(&own).code, 0);
    }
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
    let command = text(removed, &["recover"]);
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
    assert_eq!(text(listed, &["recover"]), command);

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
    let spoiled = [
        None,
        Some(String::new()),
        Some(good.replace("\"schema\":1", "\"schema\":2")),
    ];
    for text_now in spoiled {
        match &text_now {
            None => fs::remove_file(&file).unwrap(),
            Some(text_now) => fs::write(&file, text_now).unwrap(),
        }
        let doc = world.status(1);
        assert_eq!(state(&doc, "one"), "not_protected", "{text_now:?}");
        assert!(!text(row(&doc, "one"), &["reason"]).is_empty());
    }
    // And a run mends it.
    world.run(0);
    world.status(0);
    // Other rules can leave other files out.
    fs::write(world.app().join(".ckptignore"), "x\n").unwrap();
    let doc = world.status(1);
    assert!(text(row(&doc, "one"), &["reason"]).contains(".ckptignore"));
    world.run(0);
    // A worktree that no run has seen.
    world.add("two");
    let doc = world.status(1);
    assert_eq!(state(&doc, "two"), "not_protected");
    assert_eq!(state(&doc, "one"), "protected");
}

#[test]
fn status_looks_itself_and_changes_nothing() {
    let world = World::new("live");
    let (one, two) = (world.at("one"), world.add("two"));
    world.set_up();
    let kept = || fs::read(world.store().join("workspaces/protect.json")).unwrap();
    let before = kept();
    let out = world.ckpt(&["protect", "status"]);
    assert_eq!(out.code, 0, "{}", out.stdout);
    assert!(
        out.stdout.contains("no changes detected since"),
        "{}",
        out.stdout
    );
    fs::write(one.join("notes"), "1").unwrap();
    let out = world.ckpt(&["protect", "status"]);
    assert_eq!(out.code, 1);
    let said = "changed since its save, last notes; `ckpt protect --run` saves it";
    assert!(out.stdout.contains(said), "{}", out.stdout);
    let doc = world.status(1);
    assert_eq!(state(&doc, "two"), "protected");
    // The same size, and the change time that every program can set.
    fs::write(two.join(".env"), "SECRET=TWO\n").unwrap();
    let old = fs::metadata(two.join("a.txt")).unwrap().modified().unwrap();
    let env = fs::File::options().write(true).open(two.join(".env"));
    env.unwrap().set_modified(old).unwrap();
    assert_eq!(state(&world.status(1), "two"), "not_protected");
    world.remove("two");
    let doc = world.status(1);
    let why = text(row(&doc, "two"), &["reason"]);
    assert!(why.contains("Git no longer has it"), "{why}");
    assert_eq!(kept(), before);
    assert!(world.states().iter().all(|(_, state)| state == "ready"));
}

/// Agents work in the folder, and no file in it says that it is a workspace.
#[test]
fn a_command_inside_a_worktree_knows_which_workspace_it_is_in() {
    let world = World::new("inside");
    let one = world.at("one");
    fs::create_dir(one.join("src")).unwrap();
    fs::write(one.join("src/x"), "x").unwrap();
    let id = id(&world.set_up(), "one");
    let sub = one.join("src");
    for dir in [&one, &sub] {
        for args in [&["save"][..], &["log"], &["diff"], &["init"]] {
            let out = world.ckpt_in(dir, args);
            assert_eq!(out.code, 1, "{args:?}: {}", out.stdout);
            assert!(out.stderr.contains("workspace-tree"), "{}", out.stderr);
            let names = if args[0] == "log" || args[0] == "diff" {
                &id
            } else {
                "ckpt ws save"
            };
            assert!(out.stderr.contains(names), "{args:?}: {}", out.stderr);
        }
        assert_eq!(world.ckpt_in(dir, &["ws", "list"]).code, 0);
    }
    for dir in [&one, &sub] {
        let out = world.ckpt_in(dir, &["ws", "status"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert!(!out.stdout.contains("no store"), "{}", out.stdout);
    }
    fs::write(one.join("new"), "1").unwrap();
    let out = world.ckpt_in(&one, &["ws", "save", "."]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(world.head_file(&id, "new"), "1");
    // Nobody but `ws adopt` puts a marker there, and it is the same workspace.
    assert!(!one.join(MARKER).exists());
    let store = ["ws", "status", "--store", "elsewhere"];
    assert_ne!(world.ckpt_in(&one, &store).code, 0);
    let out = world.ckpt_in(&one, &["ws", "adopt", ".", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&json(&out), &["workspace", "workspace_id"]), id);
    // A copy of the folder is none.
    fs::remove_file(one.join(MARKER)).unwrap();
    let copy = world.at("copy");
    let cp = Command::new("cp").arg("-r").args([&one, &copy]).status();
    assert!(cp.unwrap().success());
    let out = world.ckpt_in(&copy, &["save"]);
    assert!(out.stderr.contains("cli/no-project"), "{}", out.stderr);
}

/// A folder as Cargo makes it, with `size` bytes of output.
fn built(target: &Path, size: usize) {
    fs::create_dir_all(target.join("debug")).unwrap();
    let tag = "Signature: 8a477f597d28d172789f06886806bc55\n# created by cargo.\n";
    fs::write(target.join("CACHEDIR.TAG"), tag).unwrap();
    fs::write(target.join("debug/out"), vec![b'x'; size]).unwrap();
}

#[test]
fn build_output_is_not_saved_where_no_file_names_it() {
    let world = World::new("built");
    let (app, one) = (world.app(), world.at("one"));
    fs::write(app.join(".git/info/exclude"), "target/\nnode_modules/\n").unwrap();
    // Its name alone, in the project's own folder, would once have written a
    // `.ckptignore` that does not know the `target/` below.
    fs::write(app.join("package.json"), "{}").unwrap();
    built(&app.join("rs/target"), 3_000_000);
    built(&one.join("rs/target"), 3_000_000);
    let out = world.ckpt(&["protect"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!app.join(".ckptignore").exists());
    assert!(out.stdout.contains("/rs/target"), "{}", out.stdout);
    let one_id = id(&world.status(0), "one");
    for (head, name) in [("main", "back-app"), (&one_id, "back-one")] {
        let back = world.at(name);
        let out = world.ckpt(&["materialize", head, back.to_str().unwrap()]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert!(back.join(".env").exists() && !back.join("rs/target").exists());
    }
    // A build is no change of what is saved; what is beside it is one.
    fs::write(one.join("rs/target/debug/out"), "other").unwrap();
    assert_eq!(state(&world.status(0), "one"), "protected");
    fs::write(one.join("rs/lib.rs"), "fn a() {}").unwrap();
    assert_eq!(state(&world.status(1), "one"), "not_protected");
}

#[test]
fn a_plain_save_names_the_build_output_that_it_leaves_out() {
    let world = World::new("plain");
    let app = world.app();
    let ignored = "target/\nbin/\nobj/\n";
    fs::write(app.join(".git/info/exclude"), ignored).unwrap();
    built(&app.join("rs/target"), 10);
    // Settings that somebody wrote can be in the `bin/` of .NET.
    for dir in ["bin", "obj"] {
        fs::create_dir(app.join(dir)).unwrap();
    }
    fs::write(app.join("a.csproj"), "<Project/>").unwrap();
    fs::write(app.join("obj/project.assets.json"), "{}").unwrap();
    fs::write(app.join("bin/appsettings.Local.json"), "{}").unwrap();
    assert_eq!(world.ckpt(&["init"]).code, 0);
    let saved = |name: &str| {
        let back = world.at(name);
        let out = world.ckpt(&["materialize", "main", back.to_str().unwrap()]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert!(back.join("bin/appsettings.Local.json").exists());
        (back.join("rs/target").exists(), back.join("obj").exists())
    };
    let out = world.ckpt(&["save"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    for said in ["/rs/target", "/obj", "not saved", "empty .ckptignore"] {
        assert!(out.stdout.contains(said), "{said}: {}", out.stdout);
    }
    assert!(!out.stdout.contains("/bin"), "{}", out.stdout);
    assert_eq!(saved("back"), (false, false));
    let diff = world.ckpt(&["diff"]);
    assert!(!diff.stdout.contains("target"), "{}", diff.stdout);
    fs::write(app.join(".ckptignore"), "").unwrap();
    let doc = world.doc(&["save"], 0);
    assert!(doc.as_object().unwrap().get("policy").is_none());
    assert_eq!(saved("back-all"), (true, true));
}

/// No save of the worktree has its output, so a restore into it leaves that
/// alone, the `bin/` of .NET too: only a plain `ckpt save` keeps it.
#[test]
fn a_restore_into_a_worktree_leaves_its_build_output_alone() {
    let world = World::new("restored");
    let (app, one) = (world.app(), world.at("one"));
    fs::write(app.join(".git/info/exclude"), "target/\nbin/\nobj/\n").unwrap();
    built(&one.join("target"), 10);
    for dir in ["bin", "obj"] {
        fs::create_dir(one.join(dir)).unwrap();
    }
    fs::write(one.join("obj/project.assets.json"), "{}").unwrap();
    fs::write(one.join("bin/app.dll"), "x").unwrap();
    fs::write(app.join("a.csproj"), "<Project/>").unwrap();
    fs::write(one.join("a.csproj"), "<Project/>").unwrap();
    assert_eq!(world.ckpt(&["protect"]).code, 0);
    let root = one.to_str().unwrap();
    let restore = ["restore-files", "main", "--root", root, "--yes"];
    let out = world.ckpt(&[&restore[..], &["--accept-different-root"]].concat());
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    for kept in ["target/debug/out", "bin/app.dll", "obj/project.assets.json"] {
        assert!(one.join(kept).exists(), "{kept}: {}", out.stdout);
    }
}

/// Whichever head is current: a load of a worktree's makes that the current one.
#[test]
fn a_restore_into_a_worktree_goes_by_the_projects_ckptignore() {
    let world = World::new("restored-rules");
    let one = world.at("one");
    world.set_up();
    fs::write(world.app().join(".ckptignore"), "notes/\n").unwrap();
    let id = id(&world.run(0), "one");
    let root = one.to_str().unwrap();
    let out = world.ckpt(&["load", &id, "--root", root, "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    fs::create_dir(one.join("notes")).unwrap();
    fs::write(one.join("notes/mine"), "mine").unwrap();
    let restore = ["restore-files", "main", "--root", root, "--yes"];
    let out = world.ckpt(&[&restore[..], &["--accept-different-root"]].concat());
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(one.join("notes/mine").exists(), "{}", out.stdout);
}

#[test]
fn the_ckptignore_of_the_main_folder_alone_counts_in_every_worktree() {
    let world = World::new("inherited");
    let (app, one) = (world.app(), world.at("one"));
    fs::write(app.join(".ckptignore"), "/big\n").unwrap();
    fs::write(app.join(".git/info/exclude"), "/big\n").unwrap();
    fs::write(one.join("big"), vec![b'x'; 3_000_000]).unwrap();
    assert_eq!(world.ckpt(&["protect"]).code, 0);
    let one_id = id(&world.status(0), "one");
    let back = world.at("back");
    let out = world.ckpt(&["materialize", &one_id, back.to_str().unwrap()]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(back.join(".env").exists() && !back.join("big").exists());
}

#[test]
fn status_shows_the_newest_removed_worktrees_and_counts_the_rest() {
    let world = World::new("history");
    let names = ["t1", "t2", "t3", "t4", "t5", "t6"];
    names.iter().for_each(|name| drop(world.add(name)));
    world.set_up();
    world.remove("one");
    world.run(0);
    names.iter().for_each(|name| world.remove(name));
    let run = world.run(0);
    assert_eq!(get(&run, &["removed"]).as_array().unwrap().len(), 6);
    let out = world.ckpt(&["protect", "status"]).stdout;
    assert_eq!(out.matches("  removed  ").count(), 6, "{out}");
    let rest = "+2 older; `ckpt ws list --all` lists them";
    assert!(out.contains(rest), "{out}");
    let one = world.at("one");
    assert!(!out.contains(one.to_str().unwrap()), "{out}");
    let doc = world.status(0);
    assert_eq!(get(&doc, &["removed"]).as_array().unwrap().len(), 7);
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
fn a_workspace_of_ckpts_own_is_in_the_list_once_and_a_released_one_is_saved() {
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

    // Released is that it may be reclaimed, not that its changes may be lost.
    for (released, late) in [("mine", "x"), ("one", "y")] {
        let tree = if released == "one" {
            world.at("one")
        } else {
            tree.clone()
        };
        assert_eq!(world.ckpt(&["ws", "release", released]).code, 0);
        fs::write(tree.join("late"), late).unwrap();
        world.status(1);
        let run = world.run(0);
        assert_eq!(get(&run, &["saved"]).as_int(), Some(1));
        let it = id(&run, tree.file_name().unwrap().to_str().unwrap());
        assert_eq!(world.head_file(&it, "late"), late);
    }
    // And it still can be.
    let out = world.ckpt(&["ws", "reclaim", "mine", "--yes", "--keep-branch"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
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
    let pending = world.status(1);
    let restored = row(&pending, name);
    assert_eq!(id(&pending, name), mine);
    assert_eq!(state(&pending, name), "not_protected");
    assert!(text(restored, &["reason"]).contains("restored, awaiting first scan"));
    assert!(!text(restored, &["checkpoint"]).is_empty());
    assert!(!text(restored, &["saved_at"]).is_empty());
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
