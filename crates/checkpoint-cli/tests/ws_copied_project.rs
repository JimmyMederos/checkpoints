//! A copy of a project (`cp -a proj copy`, or of its `.checkpoints`) has
//! records that name the trees, the trash and the repository of the project
//! that was copied. No verb in the copy changes anything of that one, whatever
//! state the workspace is in; and in a project that was moved, every verb goes
//! on working (docs/HAZARDS.md H199).
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/ws_new_support.rs"]
mod support;

#[path = "ws_copied_project/forget.rs"]
mod forget;
#[path = "ws_copied_project/moved.rs"]
mod moved;
#[path = "ws_copied_project/whose.rs"]
mod whose;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use support::{get, text, write, Out, World};

/// What is copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A repository with its store.
    Repository,
    /// A linked worktree of a repository, with a store of its own.
    LinkedWorktree,
    /// A folder inside a repository, with a store of its own. The copy is in
    /// the same repository.
    Subfolder,
    /// `.checkpoints` alone, into another worktree of the same repository.
    StoreAlone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ready,
    Released,
    Creating,
    Reclaiming,
    Quarantined,
    Reclaimed,
    Restoring,
}

const STATES: &[State] = &[
    State::Ready,
    State::Released,
    State::Creating,
    State::Reclaiming,
    State::Quarantined,
    State::Reclaimed,
    State::Restoring,
];

/// A project with the workspace `agent`, which has work that is saved nowhere.
struct Project {
    w: World,
    root: PathBuf,
    kind: Kind,
    copies: std::cell::Cell<u32>,
}

impl Project {
    fn new(tag: &str, kind: Kind) -> Project {
        let w = World::new(tag);
        let proj = w.proj();
        let origin = w.base.join("origin.git");
        w.git(&w.base, &["init", "-q", "--bare", "origin.git"]);
        let origin = origin.to_str().unwrap();
        w.git(&proj, &["remote", "add", "origin", origin]);
        w.git(&proj, &["push", "-q", "origin", "main"]);
        let root = match kind {
            Kind::Repository => proj.clone(),
            Kind::LinkedWorktree | Kind::StoreAlone => {
                let root = w.base.join("linked");
                let at = root.to_str().unwrap();
                w.git(&proj, &["worktree", "add", "-q", "-b", "dev", at]);
                root
            }
            Kind::Subfolder => proj.join("src"),
        };
        let p = Project {
            w,
            root,
            kind,
            copies: std::cell::Cell::new(0),
        };
        let at = p.root.to_str().unwrap().to_string();
        if kind != Kind::Repository {
            p.ok(&p.root, &["init", "--project", "demo", "--root", &at]);
        }
        p.ok(&p.root, &["save", "--files", "--root", &at]);
        fs::create_dir_all(p.w.base.join("ws")).unwrap();
        p
    }

    fn with(tag: &str, kind: Kind, state: State) -> Project {
        let p = Project::new(tag, kind);
        p.bring_to(state);
        p
    }

    fn tree(&self) -> PathBuf {
        self.w.base.join("ws").join("agent")
    }

    fn run(&self, dir: &Path, env: &[(&str, &str)], args: &[&str]) -> Out {
        let mut command = self.w.ckpt_command(args);
        command.current_dir(dir).envs(env.iter().copied());
        let output = command.output().expect("spawn ckpt");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> Out {
        let out = self.run(dir, &[], args);
        assert_eq!(out.code, 0, "{args:?}: {}{}", out.stdout, out.stderr);
        out
    }

    fn killed(&self, seam: &str, args: &[&str]) {
        let env = [
            ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
            ("CHECKPOINT_CRASH_AT", seam),
        ];
        let out = self.run(&self.root, &env, args);
        let said = format!("{}{}", out.stdout, out.stderr);
        assert!(said.contains("CRASH-POINT"), "{seam} {args:?}: {said}");
    }

    fn bring_to(&self, state: State) {
        let tree = self.tree();
        let at = tree.to_str().unwrap();
        let new = ["ws", "new", "agent", "--path", at];
        if state == State::Creating {
            return self.killed("ws-new:published", &new);
        }
        self.ok(&self.root, &new);
        write(&tree, "work.txt", "saved nowhere\n");
        let reclaim = ["ws", "reclaim", "agent", "--yes", "--keep-branch"];
        match state {
            State::Ready | State::Creating => {}
            State::Released => {
                self.ok(&self.root, &["ws", "release", "agent"]);
            }
            State::Reclaiming => self.killed("ws-reclaim:renamed-to-trash-unverified", &reclaim),
            State::Quarantined => {
                self.killed("ws-reclaim:renamed-to-trash-unverified", &reclaim);
                // As a stale reclaim leaves it, due since: to make one needs a
                // machine whose every process can be looked at.
                edit_record(&self.root, |record| {
                    record.set("state", "quarantined".into());
                    let mut info = get_object(record, "reclaim");
                    info.set("phase", "quarantined".into());
                    info.set("due_at", "2026-01-01T00:00:00.000Z".into());
                    record.set("reclaim", info.into());
                });
            }
            State::Reclaimed => {
                self.ok(&self.root, &reclaim);
            }
            State::Restoring => {
                self.ok(&self.root, &reclaim);
                let restore = ["ws", "restore", "agent", "--yes"];
                self.killed("ws-restore:placing-recorded", &restore);
            }
        }
    }

    /// Copy the project, as its owner would.
    fn copy(&self) -> PathBuf {
        let n = self.copies.get();
        self.copies.set(n + 1);
        let name = format!("copy-{n}");
        match self.kind {
            Kind::Repository | Kind::LinkedWorktree => {
                let to = self.w.base.join(name);
                copy_all(&self.root, &to);
                to
            }
            Kind::Subfolder => {
                let to = self.w.proj().join(name);
                copy_all(&self.root, &to);
                to
            }
            Kind::StoreAlone => {
                let to = self.w.base.join(&name);
                let at = to.to_str().unwrap();
                let add = ["worktree", "add", "-q", "-b", &name, at];
                self.w.git(&self.w.proj(), &add);
                copy_all(&self.root.join(".checkpoints"), &to.join(".checkpoints"));
                to
            }
        }
    }

    /// Every byte of the project, its repository and its workspaces.
    fn bytes(&self) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        for dir in [self.root.clone(), self.w.proj(), self.w.base.join("ws")] {
            every_file(&dir, &mut out);
        }
        // Where the copy is in the same repository, it is no part of the first
        // project.
        out.retain(|(path, _)| !path.contains("copy-"));
        out.sort();
        out.dedup();
        out
    }
}

fn get_object(record: &checkpoint_format::JsonObject, key: &str) -> checkpoint_format::JsonObject {
    record.get(key).unwrap().as_object().unwrap().clone()
}

/// The one record file of the store of `root`.
fn record_file(root: &Path) -> PathBuf {
    let dir = root.join(".checkpoints/workspaces");
    let names = support::names(&dir);
    let mut records = names
        .iter()
        .filter(|name| name.starts_with("ws-") && name.ends_with(".json"));
    let name = records.next().expect("a record");
    assert!(records.next().is_none(), "{names:?}");
    dir.join(name)
}

fn edit_record(root: &Path, edit: impl FnOnce(&mut checkpoint_format::JsonObject)) {
    let file = record_file(root);
    let read = checkpoint_format::parse_json(&fs::read_to_string(&file).unwrap()).unwrap();
    let mut record = read.as_object().unwrap().clone();
    edit(&mut record);
    let bytes = checkpoint_format::canonical_bytes(&record.into()).unwrap();
    fs::write(&file, bytes).unwrap();
}

/// What the record says of the store it belongs to.
fn recorded_store(root: &Path) -> Option<String> {
    let text = fs::read_to_string(record_file(root)).unwrap();
    let record = checkpoint_format::parse_json(&text).unwrap();
    let store = record.as_object().unwrap().get("store")?;
    store.as_str().map(str::to_owned)
}

fn copy_all(from: &Path, to: &Path) {
    if cfg!(unix) {
        let out = Command::new("cp").arg("-a").args([from, to]).output();
        let out = out.unwrap();
        assert!(out.status.success(), "{out:?}");
        return;
    }
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_all(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), to).unwrap();
        }
    }
}

fn every_file(dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        let name = path.to_string_lossy().into_owned();
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&path).unwrap();
            out.push((name, target.to_string_lossy().as_bytes().to_vec()));
        } else if meta.is_dir() {
            out.push((name + "/", Vec::new()));
            every_file(&path, out);
        } else {
            out.push((name, fs::read(&path).unwrap()));
        }
    }
}

fn store_bytes(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    every_file(&root.join(".checkpoints"), &mut out);
    out.sort();
    out
}

/// Every verb that changes a workspace or runs in one, whatever its state.
fn verbs(p: &Project, kind: Kind) -> Vec<Vec<String>> {
    let tree = p.tree().to_str().unwrap().to_string();
    let to = p.w.base.join("ws/elsewhere").to_str().unwrap().to_string();
    let mut all: Vec<Vec<&str>> = vec![
        vec!["ws", "save", "agent"],
        vec!["ws", "adopt", &tree],
        vec!["ws", "release", "agent"],
        vec!["ws", "release", "agent", "--undo"],
        vec!["ws", "verify", "agent"],
        vec!["ws", "new", "agent", "--continue"],
        vec!["ws", "reclaim", "agent", "--dry-run", "--keep-branch"],
        vec!["ws", "reclaim", "agent", "--yes", "--keep-branch"],
        vec!["ws", "reclaim", "agent", "--yes"],
        vec!["ws", "reclaim", "agent", "--move-back"],
        vec!["ws", "restore", "agent", "--dry-run"],
        vec!["ws", "restore", "agent", "--yes"],
        vec!["ws", "restore", "agent", "--to", &to, "--yes"],
        vec!["ws", "restore", "agent", "--name", "other", "--yes"],
        vec![
            "ws",
            "restore",
            "agent",
            "--to",
            &to,
            "--files-only",
            "--yes",
        ],
        vec!["ws", "restore", "agent", "--abandon"],
        vec!["ws", "reclaim", "--stale", "--dry-run", "--idle", "0s"],
        vec!["ws", "reclaim", "--stale", "--yes", "--idle", "0s"],
        vec!["ws", "reclaim", "--stale", "--yes", "--purge-only"],
        vec!["ws", "list", "--all"],
        vec!["ws", "list", "--status"],
        vec!["ws", "path", "agent"],
        vec!["ws", "status", &tree],
        vec!["ws", "setup-holder-scan"],
        // Only shown: `ws_copied_project/forget.rs` does it.
        vec!["ws", "forget", "agent"],
        vec!["ws", "forget", "--all-foreign", "--dry-run"],
        vec!["gc", "--yes"],
    ];
    if cfg!(target_os = "linux") {
        all.push(vec!["ws", "run", "agent", "--", "touch", "ran.txt"]);
        // Where the copy has a repository of its own, or is made ready there.
        if kind == Kind::Repository {
            all.push(vec!["ws", "new", "next", "--recycle"]);
        }
        all.push(vec!["ws", "new", "next", "--recycle-from", "agent"]);
    }
    // Last, because it drops the copy's own record of an unfinished one.
    all.push(vec!["ws", "new", "agent", "--abandon"]);
    let owned = |verb: Vec<&str>| verb.into_iter().map(str::to_owned).collect();
    all.into_iter().map(owned).collect()
}

/// The verbs that this state refuses as another project's. The others say
/// that they are not for a workspace in that state.
fn is_refused_as_anothers(state: State, verb: &[String]) -> bool {
    let has = |word: &str| verb.iter().any(|w| w == word);
    let is = |word: &str| verb[1] == word;
    if has("--stale") || !has("agent") && !is("adopt") {
        return false;
    }
    let history = state == State::Reclaimed;
    match verb[1].as_str() {
        "save" | "verify" => matches!(state, State::Ready | State::Released),
        "adopt" => matches!(state, State::Ready | State::Released),
        "release" => true,
        "run" => true,
        "reclaim" if has("--move-back") => true,
        "reclaim" => !history,
        "restore" if has("--abandon") => state == State::Restoring,
        "restore" => true,
        _ => false,
    }
}

fn in_the_copy(kind: Kind, states: &[State]) {
    for &state in states {
        let p = Project::with(&format!("copied-{kind:?}-{state:?}"), kind, state);
        let copy = p.copy();
        let before = p.bytes();
        for verb in verbs(&p, kind) {
            let args: Vec<&str> = verb.iter().map(String::as_str).collect();
            let own = store_bytes(&copy);
            let out = p.run(&copy, &[], &args);
            let case = format!("{kind:?} {state:?} {args:?}: {}{}", out.stdout, out.stderr);
            let after = p.bytes();
            let changed = |a: &[(String, Vec<u8>)], b: &[(String, Vec<u8>)]| {
                let gone = a.iter().filter(|entry| !b.contains(entry));
                gone.map(|(path, _)| path.clone()).collect::<Vec<_>>()
            };
            assert!(
                before == after,
                "gone or changed {:?}, new {:?} after {case}",
                changed(&before, &after),
                changed(&after, &before)
            );
            assert!(!case.contains("panicked"), "{case}");
            if is_refused_as_anothers(state, &verb) {
                assert_eq!(out.code_word(), "ws/other-store", "{case}");
                assert_eq!(out.code, 1, "{case}");
                // It names the project to go to, and how to get the files here.
                let put_away = [State::Quarantined, State::Reclaimed, State::Restoring];
                let files = case.contains("restore-files");
                assert_eq!(files, put_away.contains(&state), "{case}");
                let store = p.root.join(".checkpoints");
                assert!(case.contains(store.to_str().unwrap()), "{case}");
                let drops = verb[1] == "adopt" || case.contains("ckpt ws forget ");
                assert!(drops, "{case}");
                // Nothing was changed, as it says: not in the copy either (but
                // for the files it locks).
                let mut now = store_bytes(&copy);
                now.retain(|entry| !own.contains(entry) && !entry.0.ends_with(".lock"));
                let now: Vec<_> = now.iter().map(|(path, _)| path).collect();
                assert!(now.is_empty(), "{now:?} after {case}");
            }
            if state == State::Creating
                && verb.starts_with(&["ws", "new", "agent"].map(str::to_owned))
            {
                let word = match verb[3].as_str() {
                    "--continue" => "ws/new-resume-changed",
                    _ => "",
                };
                assert_eq!(out.code_word(), word, "{case}");
                assert_eq!(out.code == 0, word.is_empty(), "{case}");
            }
            if verb[1] == "path" {
                let told = out.stderr.contains("another project");
                assert!(told && out.stderr.contains("ckpt ws forget "), "{case}");
            }
        }
        // The sweep and the listing say so too. (`--status` does not compare a
        // tree that is the other project's.)
        let first = p.root.join(".checkpoints");
        p.ok(&copy, &["ws", "list", "--status"]);
        let listed = p.ok(&copy, &["ws", "list", "--json"]).json();
        let rows = get(&listed, &["workspaces"]).as_array().unwrap();
        match rows.iter().find(|r| text(r, &["name"]) == "agent") {
            Some(agent) => assert_eq!(Path::new(text(agent, &["other_store"])), first),
            // There `ws new --abandon` drops the copy's record, and nothing else.
            None => assert_eq!(state, State::Creating),
        }
        let sweep = ["ws", "reclaim", "--stale", "--dry-run", "--json"];
        let swept = p.run(&copy, &[], &sweep).json();
        let rows = get(&swept, &["workspaces"]).as_array().unwrap();
        // (Beside it the copy can have one of its own by now.)
        for row in rows {
            if text(row, &["workspace", "path"]) != p.tree().to_str().unwrap() {
                continue;
            }
            let reasons = get(row, &["reasons"]).as_array().unwrap();
            assert_eq!(text(row, &["verdict"]), "skip", "{state:?}");
            if state != State::Reclaimed {
                assert_eq!(text(&reasons[0], &["code"]), "ws/other-store");
            }
        }
        // The first project goes on as if there were no copy.
        p.finishes(state);
    }
}

impl Project {
    /// The project's own verbs still take the workspace from `state` to ready
    /// and away again, with its work in the rescue.
    fn finishes(&self, state: State) {
        self.finishes_at(&self.root, state);
    }

    fn finishes_at(&self, root: &Path, state: State) {
        match state {
            State::Ready | State::Released => {}
            State::Creating => {
                self.ok(root, &["ws", "new", "agent", "--continue"]);
                write(&self.tree(), "work.txt", "saved nowhere\n");
            }
            State::Quarantined => {
                self.ok(root, &["ws", "reclaim", "agent", "--move-back"]);
            }
            State::Reclaiming => {
                self.ok(root, &["ws", "reclaim", "agent", "--yes", "--keep-branch"]);
                self.ok(root, &["ws", "restore", "agent", "--yes"]);
            }
            State::Reclaimed | State::Restoring => {
                self.ok(root, &["ws", "restore", "agent", "--yes"]);
            }
        }
        let work = self.tree().join("work.txt");
        assert_eq!(fs::read_to_string(&work).unwrap(), "saved nowhere\n");
        self.ok(root, &["ws", "save", "agent"]);
        self.ok(root, &["ws", "verify", "agent"]);
        self.ok(root, &["ws", "release", "agent"]);
        self.ok(root, &["ws", "reclaim", "agent", "--yes", "--keep-branch"]);
        assert!(!self.tree().exists());
        self.ok(root, &["ws", "restore", "agent", "--yes"]);
        assert_eq!(fs::read_to_string(&work).unwrap(), "saved nowhere\n");
        let own = fs::canonicalize(root.join(".checkpoints")).unwrap();
        let named = fs::canonicalize(recorded_store(root).unwrap()).unwrap();
        assert_eq!(named, own);
    }
}

#[test]
fn a_copied_repository_leaves_the_workspaces_of_the_first_alone() {
    in_the_copy(Kind::Repository, &STATES[..4]);
}

#[test]
fn a_copied_repository_leaves_what_is_put_away_alone() {
    in_the_copy(Kind::Repository, &STATES[4..]);
}

#[test]
fn a_copied_linked_worktree_leaves_the_workspaces_of_the_first_alone() {
    in_the_copy(Kind::LinkedWorktree, STATES);
}

#[test]
fn a_copied_folder_of_a_repository_leaves_the_workspaces_of_the_first_alone() {
    in_the_copy(Kind::Subfolder, STATES);
}

#[test]
fn a_copied_store_in_the_same_repository_leaves_the_workspaces_of_the_first_alone() {
    in_the_copy(Kind::StoreAlone, STATES);
}
