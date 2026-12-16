//! Which store a workspace was made for is told by the directory, not by the
//! spelling of its path; and what cannot be told deletes nothing.

use super::*;

const PAUSE: &str = "ws-reclaim:planned-before-intent";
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
    fn made_on(&self, gone: &str) {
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
            p.name_store(named);
        }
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
fn on_no_disk() -> String {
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

/// The disk that the project was moved from does not come back. Where there is
/// no tree to adopt, `ws adopt` of the workspace's folder is the owner's word all
/// the same: no state is left that nothing ends.
#[test]
fn the_owner_can_say_it_in_every_state() {
    let verb = |state| match state {
        State::Restoring => ["ws", "restore", "agent", "--abandon"],
        _ => ["ws", "reclaim", "agent", "--yes"],
    };
    for state in [State::Reclaiming, State::Quarantined, State::Restoring] {
        let p = Project::with(&format!("whose-{state:?}"), Kind::Repository, state);
        p.made_on(&on_no_disk());
        let before = p.bytes();
        let out = p.run(&p.root, &[], &verb(state));
        let case = format!("{state:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(out.code_word(), "ws/cannot-tell", "{case}");
        let tree = p.tree();
        assert!(
            case.contains("ws adopt") && case.contains(tree.to_str().unwrap()),
            "{case}"
        );

        let claimed = p.ok(&p.root, &["ws", "adopt", tree.to_str().unwrap(), "--json"]);
        assert_eq!(text(&claimed.json(), &["action"]), "claimed");
        let file = record_file(&p.root);
        let others = |all: Vec<(String, Vec<u8>)>| {
            let not_it =
                |(path, _): &(String, Vec<u8>)| Path::new(path) != file && !path.ends_with(".lock");
            all.into_iter().filter(not_it).collect::<Vec<_>>()
        };
        assert!(others(p.bytes()) == others(before), "{state:?}");
        if state == State::Quarantined {
            p.ok(&p.root, &["ws", "reclaim", "agent", "--move-back"]);
        } else {
            p.ok(&p.root, &verb(state));
        }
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

/// The record says nothing of a store, as ckpt 0.1.0 wrote it, and there is no
/// tree to ask: then it is the project of its repository.
#[test]
fn an_older_record_without_a_tree_is_told_by_its_repository() {
    let restore = ["ws", "restore", "agent", "--yes"];
    for kind in [Kind::Repository, Kind::LinkedWorktree, Kind::StoreAlone] {
        let p = Project::with(&format!("whose-older-{kind:?}"), kind, State::Reclaimed);
        edit_record(&p.root, |record| {
            record.remove("store");
        });
        let copy = p.copy();
        let before = p.bytes();
        let out = p.run(&copy, &[], &restore);
        let case = format!("{kind:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(out.code_word(), "ws/other-store", "{case}");
        assert!(p.bytes() == before, "{case}");
        p.ok(&p.root, &restore);
        assert!(recorded_store(&p.root).is_some());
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
}

/// The plan found the workspace to be this project's. Before anything is
/// written it is asked again, under the store lock.
#[test]
fn a_project_that_comes_back_before_the_first_change_keeps_its_workspace() {
    // The pause register law: the first four are armed elsewhere.
    assert_eq!(checkpoint_format::seam::WS_PAUSE_POINTS[4..], [PAUSE]);
    let p = Project::with("whose-late", Kind::Repository, State::Ready);
    let aside = p.w.base.join("aside");
    copy_all(&p.root, &aside);
    let first = p.w.base.join("first");
    p.name_store(first.join(".checkpoints").to_str().unwrap());
    let before = p.tree_bytes();

    let (signal, release) = (p.w.base.join("signal"), p.w.base.join("release"));
    let mut command = p.w.ckpt_command(RECLAIM);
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
            panic!("never waited: {:?}", child.wait_with_output());
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    fs::rename(&aside, &first).unwrap();
    fs::write(&release, "go").unwrap();
    let out = child.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("ws/other-store"), "{said}");
    assert!(p.tree_bytes() == before);
    let record = fs::read_to_string(record_file(&p.root)).unwrap();
    assert!(record.contains("\"ready\""), "{record}");
}
