//! Which store a workspace was made for is told by the directory, not by the
//! spelling of its path; and what cannot be told deletes nothing.

use super::*;

const PAUSE: &str = "ws-owner:before-gate";
const RECLAIM: &[&str] = &["ws", "reclaim", "agent", "--yes", "--keep-branch"];

impl Project {
    /// Let the marker, and the record with it, name `store`.
    fn name_store(&self, store: &str) {
        let marker = self.tree().join(".checkpoint-workspace");
        let read = fs::read_to_string(&marker).unwrap();
        let read = checkpoint_format::parse_json(&read).unwrap();
        let mut object = read.as_object().unwrap().clone();
        object.set("store", store.into());
        let bytes = checkpoint_format::canonical_bytes(&object.into()).unwrap();
        fs::write(&marker, bytes).unwrap();
        edit_record(&self.root, |record| made_for(record, store));
    }

    /// Let every marker and the record name `gone`, wherever the tree is.
    pub(super) fn made_on(&self, gone: &str) {
        let mut found = Vec::new();
        markers(&self.w.base.join("ws"), &mut found);
        let written = |path: &str| {
            checkpoint_format::canonicalize(&checkpoint_format::JsonValue::from(path)).unwrap()
        };
        let own = written(self.root.join(".checkpoints").to_str().unwrap());
        for marker in &found {
            let read = fs::read_to_string(marker).unwrap();
            assert!(read.contains(&own), "{read}");
            fs::write(marker, read.replace(&own, &written(gone))).unwrap();
        }
        edit_record(&self.root, |record| made_for(record, gone));
    }

    fn tree_bytes(&self) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        every_file(&self.tree(), &mut out);
        out
    }

    fn marker_store(&self) -> String {
        let marker = self.tree().join(".checkpoint-workspace");
        let marker = fs::read_to_string(marker).unwrap();
        let marker = checkpoint_format::parse_json(&marker).unwrap();
        text(&marker, &["store"]).to_string()
    }
}

/// Let `record` name `store` as the one that the workspace was made for.
fn made_for(record: &mut checkpoint_format::JsonObject, store: &str) {
    record.set("store", store.into());
    let mut create = get_object(record, "create");
    create.set("store", store.into());
    record.set("create", create.into());
}

/// A link to the folder `to`, as a user without rights can make one.
fn link(to: &Path, at: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(to, at).unwrap();
    #[cfg(windows)]
    {
        let mut mklink = Command::new("cmd");
        let out = mklink.args(["/c", "mklink", "/J"]).args([at, to]).output();
        let out = out.unwrap();
        assert!(out.status.success(), "{out:?}");
    }
}

#[test]
fn a_store_that_is_spelled_differently_is_the_same_store() {
    let p = Project::with("whose-spelled", Kind::Repository, State::Ready);
    let linked = p.w.base.join("by-a-link");
    link(&p.root, &linked);
    let real = p.root.join(".checkpoints");
    let text = |path: PathBuf| path.to_str().unwrap().to_string();
    let mut spelled = vec![
        text(real.clone()),
        text(linked.join(".checkpoints")),
        text(p.root.join("src/../.checkpoints")),
    ];
    if cfg!(windows) {
        spelled.push(text(real.clone()).to_uppercase());
        spelled.push(text(real.clone()).replace('\\', "/"));
        spelled.push(format!(r"\\?\{}", text(real.clone())));
        spelled.push(short_name(&real));
    }
    for named in &spelled {
        // Both ways: as the marker has it, and as the command is given it.
        p.name_store(named);
        for given in &spelled {
            let store = format!("--store={given}");
            p.ok(&p.w.base, &["ws", "save", "agent", &store]);
            // It leads here, so it stays: the path given may be one that only
            // this command has (a mount of a container).
            assert_eq!(&recorded_store(&p.root).unwrap(), named, "{given}");
            assert_eq!(&p.marker_store(), named, "{given}");
        }
        p.ok(&p.root, &["ws", "adopt", p.tree().to_str().unwrap()]);
        assert_eq!(&p.marker_store(), named);
        assert_eq!(&recorded_store(&p.root).unwrap(), named);
        p.ok(&linked, RECLAIM);
        p.ok(&linked, &["ws", "restore", "agent", "--yes"]);
    }
}

/// The 8.3 name, where the volume gives them.
#[cfg(windows)]
fn short_name(path: &Path) -> String {
    let script = format!(
        "(New-Object -ComObject Scripting.FileSystemObject).GetFolder('{}').ShortPath",
        path.display()
    );
    let mut shell = Command::new("powershell");
    let out = shell.args(["-NoProfile", "-Command", &script]).output();
    String::from_utf8(out.unwrap().stdout)
        .unwrap()
        .trim()
        .into()
}

#[cfg(unix)]
fn short_name(path: &Path) -> String {
    path.to_str().unwrap().into()
}

/// A store on a disk that is not attached.
pub(super) fn on_no_disk() -> String {
    if cfg!(windows) {
        let free = ('D'..='Z').rev().map(|letter| format!(r"{letter}:\"));
        let mut free = free.filter(|root| !Path::new(root).exists());
        format!(r"{}proj\.checkpoints", free.next().expect("a free letter"))
    } else {
        "/run/media/nobody/ckpt-no-such-disk/proj/.checkpoints".into()
    }
}

#[test]
fn what_cannot_be_told_deletes_nothing_until_the_owner_says_it() {
    let p = Project::with("whose-unattached", Kind::Repository, State::Released);
    let gone = on_no_disk();
    p.name_store(&gone);
    let before = p.tree_bytes();
    let dry = ["ws", "reclaim", "agent", "--dry-run", "--keep-branch"];
    for verb in [RECLAIM, &dry] {
        let out = p.run(&p.root, &[], verb);
        let case = format!("{verb:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(out.code_word(), "ws/cannot-tell", "{case}");
        assert_eq!(out.code, 3, "{case}");
        assert!(case.contains(&gone) && case.contains("ws adopt"), "{case}");
        let mount = case.contains("another mount of this same project");
        assert_eq!(mount, cfg!(unix), "{case}");
        assert!(p.tree_bytes() == before, "{case}");
    }
    let sweep = ["ws", "reclaim", "--stale", "--yes", "--json"];
    let out = p.run(&p.root, &[], &sweep);
    assert_eq!(out.code, 3, "{}", out.stderr);
    let swept = out.json();
    let row = &get(&swept, &["workspaces"]).as_array().unwrap()[0];
    assert_eq!(text(row, &["verdict"]), "cannot_tell");
    assert!(p.tree().join("work.txt").exists());

    // What deletes nothing goes on, and does not make the record say more than
    // is known.
    p.ok(&p.root, &["ws", "save", "agent"]);
    assert_eq!(recorded_store(&p.root).unwrap(), gone);
    assert_eq!(p.run(&p.root, &[], RECLAIM).code, 3);

    // `ws adopt` is the owner's word that it is this project's.
    let tree = p.tree();
    p.ok(&p.root, &["ws", "adopt", tree.to_str().unwrap()]);
    let own = fs::canonicalize(p.root.join(".checkpoints")).unwrap();
    for named in [p.marker_store(), recorded_store(&p.root).unwrap()] {
        assert_eq!(fs::canonicalize(named).unwrap(), own);
    }
    p.ok(&p.root, RECLAIM);
}

/// Every marker below `dir`.
fn markers(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().unwrap() == ".checkpoint-workspace" {
            out.push(path);
        } else if fs::symlink_metadata(&path).unwrap().is_dir() {
            markers(&path, out);
        }
    }
}

/// The `ckpt ws adopt` that `said` has between backticks, run in `dir` as a person
/// pastes it.
fn pasted(p: &Project, dir: &Path, said: &str) -> Out {
    pasted_as(p, dir, said, "ckpt ws adopt ", "")
}

/// [`pasted`] of the first command that begins with `verb`, with `more` after it.
pub(super) fn pasted_as(p: &Project, dir: &Path, said: &str, verb: &str, more: &str) -> Out {
    let at = said.find(verb).unwrap_or_else(|| panic!("{said}"));
    let before = &said[..at];
    let fence = &before[before.trim_end_matches('`').len()..];
    assert!(!fence.is_empty(), "{said}");
    let command = &said[at + "ckpt ".len()..];
    let command = format!("{}{more}", &command[..command.find(fence).unwrap()]);
    let mut shell = if cfg!(windows) {
        let ckpt = format!("& '{}' {command}; exit $LASTEXITCODE", support::BIN);
        let mut shell = Command::new("powershell");
        shell.args(["-NoProfile", "-NonInteractive", "-Command", &ckpt]);
        shell
    } else {
        let mut shell = Command::new("sh");
        shell.args(["-c", &format!("'{}' {command}", support::BIN)]);
        shell
    };
    p.w.env(&mut shell);
    let out = shell.current_dir(dir).output().unwrap();
    Out {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// The disk that the project was moved from does not come back. `ws adopt`, as
/// the refusal has it, is the owner's word in every state, also where no tree is
/// left to adopt; and then everything goes on.
#[test]
fn the_owner_can_say_it_in_every_state() {
    let reclaim = ["ws", "reclaim", "agent", "--yes", "--keep-branch"].as_slice();
    let restore = ["ws", "restore", "agent", "--yes"].as_slice();
    let move_back = ["ws", "reclaim", "agent", "--move-back"].as_slice();
    let abandon = ["ws", "restore", "agent", "--abandon"].as_slice();
    let cases = [
        (State::Ready, reclaim),
        (State::Released, reclaim),
        (State::Reclaiming, reclaim),
        (State::Quarantined, move_back),
        (State::Reclaimed, restore),
        (State::Restoring, restore),
        (State::Restoring, abandon),
    ];
    for (state, verb) in cases {
        // A path that a shell would take apart.
        let tag = format!("whose it's $(id) {state:?}");
        let p = Project::with(&tag, Kind::Repository, state);
        p.made_on(&on_no_disk());
        let before = p.bytes();
        let out = p.run(&p.root, &[], verb);
        let case = format!("{state:?} {verb:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(out.code_word(), "ws/cannot-tell", "{case}");
        let unlocked = |all: Vec<(String, Vec<u8>)>| {
            let kept = |(path, _): &(String, Vec<u8>)| !path.ends_with(".lock");
            all.into_iter().filter(kept).collect::<Vec<_>>()
        };
        assert!(unlocked(p.bytes()) == unlocked(before), "{case}");

        let put_away = [State::Quarantined, State::Reclaimed, State::Restoring];
        let files = case.contains("restore-files");
        assert_eq!(files, put_away.contains(&state), "{case}");

        let adopted = pasted(&p, &p.root, &out.stderr);
        let said = format!("{case}\n{}{}", adopted.stdout, adopted.stderr);
        assert_eq!(adopted.code, 0, "{said}");
        p.ok(&p.root, verb);
    }
}

/// The states in which a tree is there, or was, and the marker does not help.
#[test]
fn the_owner_can_say_it_of_a_ready_workspace_without_a_marker_or_a_tree() {
    let gone = on_no_disk();
    // ckpt of another version wrote a marker that names no store.
    let p = Project::with("whose-no-store", Kind::Repository, State::Ready);
    edit_record(&p.root, |record| made_for(record, &gone));
    let marker = p.tree().join(".checkpoint-workspace");
    let read = checkpoint_format::parse_json(&fs::read_to_string(&marker).unwrap()).unwrap();
    let mut without = read.as_object().unwrap().clone();
    without.remove("store");
    let bytes = checkpoint_format::canonical_bytes(&without.into()).unwrap();
    fs::write(&marker, bytes).unwrap();
    let out = p.run(&p.root, &[], RECLAIM);
    assert_eq!(out.code_word(), "ws/cannot-tell", "{}", out.stderr);
    assert_eq!(pasted(&p, &p.root, &out.stderr).code, 0);
    p.ok(&p.root, RECLAIM);

    // Somebody deleted the tree, or put a file there.
    for instead in [false, true] {
        without_a_tree(&gone, instead);
    }
}

fn without_a_tree(gone: &str, a_file_instead: bool) {
    let take = |p: &Project| {
        fs::rename(p.tree(), p.w.base.join("away")).unwrap();
        if a_file_instead {
            fs::write(p.tree(), "a file").unwrap();
        }
    };
    let p = Project::with("whose-no-tree", Kind::Repository, State::Ready);
    p.made_on(gone);
    take(&p);
    let out = p.run(&p.root, &[], RECLAIM);
    assert_eq!(out.code_word(), "ws/cannot-tell", "{}", out.stderr);
    let adopted = pasted(&p, &p.root, &out.stderr);
    assert_eq!(adopted.code, 0, "{}{}", adopted.stdout, adopted.stderr);
    // As in a project whose workspace was always its own.
    let own = Project::with("whose-own-no-tree", Kind::Repository, State::Ready);
    take(&own);
    let want = own.run(&own.root, &[], RECLAIM);
    let out = p.run(&p.root, &[], RECLAIM);
    assert_ne!(want.code_word(), "ws/cannot-tell", "{}", want.stderr);
    assert_eq!(out.code_word(), want.code_word(), "{}", out.stderr);
}

/// By any path that leads there, also where the folder itself is gone.
#[test]
fn the_owner_can_say_it_by_another_spelling() {
    for spelling in ["dots", "link"] {
        let p = Project::with("whose-spelling", Kind::Repository, State::Reclaiming);
        p.made_on(&on_no_disk());
        let ws = p.w.base.join("ws");
        let given = if spelling == "dots" {
            ws.join("../ws/agent")
        } else {
            let linked = p.w.base.join("linked-ws");
            link(&ws, &linked);
            linked.join("agent")
        };
        let given = given.to_str().unwrap();
        let claimed = p.ok(&p.root, &["ws", "adopt", given, "--json"]).json();
        assert_eq!(text(&claimed, &["action"]), "claimed", "{spelling}");
        p.ok(&p.root, RECLAIM);
    }
}

/// An unfinished `ws new` is ckpt's own, half made: it can be ended all the
/// same.
#[test]
fn an_unfinished_new_that_cannot_be_told_can_be_ended() {
    let p = Project::with("whose-creating", Kind::Repository, State::Creating);
    p.made_on(&on_no_disk());
    p.ok(&p.root, &["ws", "new", "agent", "--abandon"]);
    let listed = p.ok(&p.root, &["ws", "list", "--all", "--json"]).json();
    assert!(get(&listed, &["workspaces"]).as_array().unwrap().is_empty());
}

impl Project {
    /// Let the record say nothing of a store, as ckpt 0.1.0 wrote it.
    pub(super) fn made_by_an_older_ckpt(&self) {
        edit_record(&self.root, |record| {
            record.remove("store");
            let mut create = get_object(record, "create");
            create.remove("store");
            record.set("create", create.into());
        });
    }
}

/// In a copy of a project of ckpt 0.1.0 nothing deletes or changes anything of the
/// first one, in any state. (`ws adopt` is not run: in a copy it is a wrong word of
/// the owner, where nothing is left to tell.)
#[test]
fn a_copy_of_a_project_of_an_older_ckpt_changes_nothing_of_the_first() {
    for kind in [Kind::Repository, Kind::LinkedWorktree, Kind::StoreAlone] {
        for &state in STATES {
            let p = Project::with(&format!("whose-old-{kind:?}-{state:?}"), kind, state);
            p.made_by_an_older_ckpt();
            let copy = p.copy();
            let before = p.bytes();
            for verb in verbs(&p, kind) {
                let args: Vec<&str> = verb.iter().map(String::as_str).collect();
                if args[1] == "adopt" {
                    continue;
                }
                let out = p.run(&copy, &[], &args);
                let case = format!("{kind:?} {state:?} {args:?}: {}{}", out.stdout, out.stderr);
                assert!(p.bytes() == before, "{case}");
                let deletes = args[1] == "restore" && !args.contains(&"--abandon");
                if state == State::Reclaimed && deletes {
                    assert_eq!(out.code_word(), "ws/cannot-tell", "{case}");
                    assert_eq!(out.code, 3, "{case}");
                }
            }
        }
    }
}

/// The record says nothing of a store, as ckpt 0.1.0 wrote it, and there is no
/// tree to ask: then it is the project of its repository. Where another store in
/// the repository has the record nobody can say, and nothing is written down.
#[test]
fn an_older_record_without_a_tree_is_told_by_its_repository() {
    let restore = ["ws", "restore", "agent", "--yes"];
    for kind in [Kind::Repository, Kind::LinkedWorktree, Kind::StoreAlone] {
        let p = Project::with(&format!("whose-older-{kind:?}"), kind, State::Reclaimed);
        p.made_by_an_older_ckpt();
        let copy = p.copy();
        let before = p.bytes();
        let read = |root: &Path| fs::read(record_file(root)).unwrap();
        let records = (read(&p.root), read(&copy));
        let alone = kind == Kind::StoreAlone;
        let word = "ws/cannot-tell";
        let out = p.run(&copy, &[], &restore);
        let case = format!("{kind:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(out.code_word(), word, "{case}");
        assert!(p.bytes() == before, "{case}");
        if alone {
            let out = p.run(&p.root, &[], &["ws", "restore", "agent", "--dry-run"]);
            assert_eq!(out.code_word(), word, "a dry run says it too: {case}");
            let out = p.run(&p.root, &[], &restore);
            assert_eq!(out.code_word(), word, "{case}");
            assert_eq!((read(&p.root), read(&copy)), records);
            // The owner says it, and then the copy knows too.
            assert_eq!(pasted(&p, &p.root, &out.stderr).code, 0, "{}", out.stderr);
        }
        p.ok(&p.root, &restore);
        p.ok(&p.root, &["ws", "save", "agent"]);
        assert!(recorded_store(&p.root).is_some());
        let out = p.run(&copy, &[], &restore);
        assert_eq!(out.code_word(), "ws/other-store", "{kind:?}");
    }
}

/// Another project's folder, with no copy in play: to adopt it would write
/// over the marker that its own project knows it by.
#[test]
fn the_folder_of_another_project_is_not_adopted() {
    let p = Project::with("whose-adopt", Kind::Repository, State::Ready);
    let other = p.w.base.join("other");
    fs::create_dir(&other).unwrap();
    let at = other.to_str().unwrap();
    p.ok(&other, &["init", "--project", "other", "--root", at]);
    let before = p.bytes();
    let tree = p.tree();
    let adopt = ["ws", "adopt", tree.to_str().unwrap()];
    let out = p.run(&other, &[], &adopt);
    assert_eq!(out.code_word(), "ws/other-store", "{}", out.stderr);
    assert!(p.bytes() == before);

    // A copy of the folder is nobody's, and is taken.
    let copied = p.w.base.join("copied-tree");
    copy_all(&tree, &copied);
    fs::remove_file(copied.join(".git")).unwrap();
    p.ok(&other, &["ws", "adopt", copied.to_str().unwrap()]);

    // In a copy of the project too, also when the marker is gone.
    let copy = p.copy();
    fs::remove_file(tree.join(".checkpoint-workspace")).unwrap();
    let before = p.bytes();
    let out = p.run(&copy, &[], &adopt);
    assert_eq!(out.code_word(), "ws/other-store", "{}", out.stderr);
    assert!(p.bytes() == before);
    p.ok(&p.root, &adopt);

    // `ckpt protect` leaves an id in Git's folder of it, and no marker.
    #[cfg(target_os = "linux")]
    {
        fs::remove_file(tree.join(".checkpoint-workspace")).unwrap();
        p.ok(&p.root, &["protect", "--run"]);
        assert!(!tree.join(".checkpoint-workspace").exists());
        let before = p.bytes();
        for root in [&other, &copy] {
            let out = p.run(root, &[], &adopt);
            assert_eq!(out.code_word(), "ws/other-store", "{}", out.stderr);
            assert!(p.bytes() == before);
        }
        // A run in the copy finds the first project's worktrees in the copied
        // repository, and changes nothing of them.
        let out = p.run(&copy, &[], &["protect", "--run"]);
        assert_eq!(out.code, 1, "{}", out.stdout);
        assert!(out.stdout.contains("NOT PROTECTED"), "{}", out.stdout);
        assert!(p.bytes() == before);
    }
}

/// The folder of a project whose store cannot be looked at now: to adopt it here
/// would write over the only marker that it has, and a reclaim here would then
/// delete its tree. Its own project may, which has a record of it.
#[test]
fn the_folder_of_a_project_that_cannot_be_looked_at_is_not_adopted() {
    let p = Project::with("whose-adopt-away", Kind::Repository, State::Ready);
    let other = p.w.base.join("other");
    fs::create_dir(&other).unwrap();
    let at = other.to_str().unwrap();
    p.ok(&other, &["init", "--project", "other", "--root", at]);
    let tree = p.tree();
    let adopt = ["ws", "adopt", tree.to_str().unwrap()];
    let refused = |what: &str, store: &str, before: &[(String, Vec<u8>)], out: &Out| {
        let case = format!("{what}: {}{}", out.stdout, out.stderr);
        assert_eq!(out.code_word(), "ws/cannot-tell", "{case}");
        assert_eq!(out.code, 3, "{case}");
        assert!(case.contains(store), "{case}");
        let way = if cfg!(windows) { "::Delete(" } else { "rm -- " };
        assert!(case.contains(way), "{case}");
        assert!(p.tree_bytes() == before, "{case}");
        let listed = p.ok(&other, &["ws", "list", "--all", "--json"]).json();
        let rows = get(&listed, &["workspaces"]).as_array().unwrap();
        assert!(rows.is_empty(), "{case}");
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let store = p.root.join(".checkpoints");
        let before = p.tree_bytes();
        if fs::metadata("/proc/self").is_ok_and(|me| std::os::unix::fs::MetadataExt::uid(&me) == 0)
        {
            eprintln!("SKIPPED the unreadable store: root reads everything");
        } else {
            let mode = |mode| fs::set_permissions(&store, fs::Permissions::from_mode(mode));
            mode(0o000).unwrap();
            let out = p.run(&other, &[], &adopt);
            mode(0o755).unwrap();
            refused("unreadable", store.to_str().unwrap(), &before, &out);
        }
    }

    let gone = on_no_disk();
    p.made_on(&gone);
    let before = p.tree_bytes();
    let out = p.run(&other, &[], &adopt);
    refused("not attached", &gone, &before, &out);

    p.ok(&p.root, &adopt);
    let own = fs::canonicalize(p.root.join(".checkpoints")).unwrap();
    assert_eq!(fs::canonicalize(p.marker_store()).unwrap(), own);
    let out = p.run(&other, &[], &adopt);
    assert_eq!(out.code_word(), "ws/other-store", "{}", out.stderr);
}

/// The plan found the workspace to be this project's. Every verb that deletes or
/// moves asks once more under the store lock, before it changes anything.
#[test]
fn a_project_that_comes_back_before_the_first_change_keeps_its_workspace() {
    // The pause register law: the first four are armed elsewhere.
    assert_eq!(checkpoint_format::seam::WS_PAUSE_POINTS[4..], [PAUSE]);
    let mut cases = vec![
        (State::Ready, RECLAIM),
        (State::Reclaiming, RECLAIM),
        (
            State::Quarantined,
            &["ws", "reclaim", "agent", "--move-back"],
        ),
        (State::Reclaimed, &["ws", "restore", "agent", "--yes"]),
        (State::Restoring, &["ws", "restore", "agent", "--yes"]),
        (State::Restoring, &["ws", "restore", "agent", "--abandon"]),
    ];
    if cfg!(unix) {
        cases.push((State::Creating, &["ws", "new", "agent", "--continue"]));
        cases.push((State::Creating, &["ws", "new", "agent", "--abandon"]));
    }
    for (state, verb) in cases {
        let p = Project::with(&format!("whose-late-{state:?}"), Kind::Repository, state);
        let aside = p.w.base.join("aside");
        copy_all(&p.root, &aside);
        let first = p.w.base.join("first");
        p.made_on(first.join(".checkpoints").to_str().unwrap());
        let case = format!("{state:?} {verb:?}");
        let before = p.bytes();

        let (signal, release) = (p.w.base.join("signal"), p.w.base.join("release"));
        let mut command = p.w.ckpt_command(verb);
        command
            .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
            .env("CHECKPOINT_PAUSE_AT", PAUSE)
            .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
            .env("CHECKPOINT_PAUSE_RELEASE", &release)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = command.spawn().unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !signal.exists() {
            if child.try_wait().unwrap().is_some() || std::time::Instant::now() > until {
                let _ = child.kill();
                panic!("{case} never waited: {:?}", child.wait_with_output());
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        fs::rename(&aside, &first).unwrap();
        fs::write(&release, "go").unwrap();
        let out = child.wait_with_output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains("ws/other-store"), "{case}: {said}");
        // Not even a lock of Git's, or a folder for the trash.
        let (mut gone, mut new) = (before.clone(), p.bytes());
        gone.retain(|entry| !new.contains(entry));
        new.retain(|entry| !before.contains(entry) && !entry.0.ends_with(".lock"));
        let names = |all: Vec<(String, Vec<u8>)>| all.into_iter().map(|e| e.0).collect::<Vec<_>>();
        assert_eq!((names(gone), names(new)), (vec![], vec![]), "{case}");
    }
}
