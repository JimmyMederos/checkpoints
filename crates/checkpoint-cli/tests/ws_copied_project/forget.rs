//! `ws forget` in a copy drops this store's record of a workspace that is the first
//! project's, and nothing else anywhere.

use super::whose::{on_no_disk, pasted_as};
use super::*;

const FORGET: &[&str] = &["ws", "forget", "agent", "--yes", "--json"];
const ALL: &[&str] = &["ws", "forget", "--all-foreign", "--yes", "--json"];

/// The record files of the store of `root`.
fn records(root: &Path) -> Vec<String> {
    let mut names = support::names(&root.join(".checkpoints/workspaces"));
    names.retain(|name| name.starts_with("ws-") && name.ends_with(".json"));
    names
}

/// What is in `a` and not in `b`, but for the lock of the store.
fn gone(a: &[(String, Vec<u8>)], b: &[(String, Vec<u8>)]) -> Vec<String> {
    let gone = a.iter().filter(|entry| !b.contains(entry));
    let names = gone.map(|(path, _)| path.clone());
    names.filter(|path| !path.ends_with(".lock")).collect()
}

/// What a collection in the store of `dir` would do. Without what says when it was
/// asked.
fn collected(p: &Project, dir: &Path) -> Vec<String> {
    let out = p.ok(dir, &["gc", "--dry-run"]);
    out.stdout.lines().map(str::to_owned).collect()
}

/// The states whose work is in the store by then.
fn is_saved(state: State) -> bool {
    !matches!(state, State::Ready | State::Released | State::Creating)
}

fn forgets(kind: Kind, states: &[State]) {
    for &state in states {
        let p = Project::with(&format!("forget-{kind:?}-{state:?}"), kind, state);
        let copy = p.copy();
        let first = p.bytes();
        let own = store_bytes(&copy);
        let record = record_file(&copy);
        let would_collect = collected(&p, &copy);

        // Without --yes it only says it.
        let shown = p.ok(&copy, &["ws", "forget", "agent"]);
        let case = format!("{kind:?} {state:?}: {}{}", shown.stdout, shown.stderr);
        assert!(shown.stdout.starts_with("would forget agent"), "{case}");
        let all = p
            .ok(&copy, &["ws", "forget", "--all-foreign", "--json"])
            .json();
        assert_eq!(text(&all, &["action"]), "would_forget", "{case}");
        assert_eq!(gone(&own, &store_bytes(&copy)), [""; 0], "{case}");
        assert_eq!(gone(&store_bytes(&copy), &own), [""; 0], "{case}");
        assert!(p.bytes() == first, "{case}");

        let done = p.ok(&copy, FORGET).json();
        assert_eq!(text(&done, &["action"]), "forgotten", "{case}");
        let rows = get(&done, &["workspaces"]).as_array().unwrap();
        let store = p.root.join(".checkpoints");
        assert_eq!(Path::new(text(&rows[0], &["other_store"])), store, "{case}");
        // The record is gone, and that is all.
        let now = store_bytes(&copy);
        let dropped = gone(&own, &now);
        let dropped: Vec<&Path> = dropped.iter().map(Path::new).collect();
        assert_eq!(dropped, [record.as_path()], "{case}");
        assert_eq!(gone(&now, &own), [""; 0], "{case}");
        assert!(p.bytes() == first, "{case}");
        assert_eq!(records(&copy), [""; 0], "{case}");

        // A collection takes what it would have taken, and no file of the rescue.
        assert_eq!(collected(&p, &copy), would_collect, "{case}");
        p.ok(&copy, &["gc", "--yes"]);
        let kept = get(&rows[0], &["kept"]).as_array().unwrap();
        assert_eq!(!kept.is_empty(), is_saved(state), "{case}");
        if let Some(head) = kept.first() {
            let head = text(head, &["head"]);
            let into = p.w.base.join(format!("files-{state:?}"));
            fs::create_dir(&into).unwrap();
            let into_text = into.to_str().unwrap();
            let files = ["restore-files", head, "--root", into_text];
            let flags = ["--accept-different-root", "--yes"];
            p.ok(&copy, &[&files[..], &flags].concat());
            let work = fs::read_to_string(into.join("work.txt")).unwrap();
            assert_eq!(work, "saved nowhere\n", "{case}");
        }
        // The folder is still no one's to take from the first project.
        if p.tree().exists() && state != State::Creating {
            let adopt = ["ws", "adopt", p.tree().to_str().unwrap()].map(str::to_owned);
            let out = p.run(&copy, &[], &adopt.each_ref().map(String::as_str));
            assert_eq!(out.code_word(), "ws/other-store", "{case}");
        }
        assert!(p.bytes() == first, "{case}");
        p.finishes(state);
    }
}

#[test]
fn a_copied_repository_forgets_the_workspaces_of_the_first() {
    forgets(Kind::Repository, STATES);
}

#[test]
fn a_copied_linked_worktree_forgets_the_workspaces_of_the_first() {
    forgets(Kind::LinkedWorktree, STATES);
}

#[test]
fn a_copied_folder_of_a_repository_forgets_the_workspaces_of_the_first() {
    forgets(Kind::Subfolder, STATES);
}

#[test]
fn a_copied_store_in_the_same_repository_forgets_the_workspaces_of_the_first() {
    forgets(Kind::StoreAlone, STATES);
}

/// What is said to somebody who wants to forget their own workspace, for each state:
/// a part of the command that ends it.
fn ends(state: State) -> &'static str {
    match state {
        State::Ready | State::Released => "--dry-run",
        State::Creating => "--abandon",
        State::Reclaiming => "ws reclaim agent",
        State::Quarantined => "--move-back",
        State::Reclaimed => "ws restore",
        State::Restoring => "--abandon",
    }
}

fn refuses_its_own(p: &Project, root: &Path, state: State) {
    let before = store_bytes(root);
    let out = p.run(root, &[], &["ws", "forget", "agent", "--yes"]);
    let case = format!("{state:?}: {}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/own-workspace", "{case}");
    assert_eq!(out.code, 1, "{case}");
    assert!(case.contains(ends(state)), "{case}");
    let all = p.ok(root, ALL).json();
    let rows = get(&all, &["workspaces"]).as_array().unwrap();
    assert!(rows.is_empty(), "{case}");
    assert_eq!(gone(&before, &store_bytes(root)), [""; 0], "{case}");
}

#[test]
fn a_project_does_not_forget_its_own_workspaces_also_after_it_was_moved() {
    for &state in STATES {
        let p = Project::with(&format!("forget-own-{state:?}"), Kind::Repository, state);
        refuses_its_own(&p, &p.root, state);
        let listed = p.ok(&p.root, &["ws", "list", "--all"]).stdout;
        assert!(!listed.contains("ws forget"), "{listed}");
        let root = p.moved();
        refuses_its_own(&p, &root, state);
    }
}

#[test]
fn what_cannot_be_told_is_not_forgotten() {
    for state in [State::Ready, State::Reclaimed] {
        let tag = format!("forget-unknown-{state:?}");
        let p = Project::with(&tag, Kind::Repository, state);
        let gone_disk = on_no_disk();
        p.made_on(&gone_disk);
        let before = store_bytes(&p.root);
        let out = p.run(&p.root, &[], &["ws", "forget", "agent", "--yes"]);
        let case = format!("{state:?}: {}{}", out.stdout, out.stderr);
        assert_eq!(out.code_word(), "ws/cannot-tell", "{case}");
        assert_eq!(out.code, 3, "{case}");
        assert!(case.contains(&gone_disk), "{case}");
        let all = p.run(&p.root, &[], ALL);
        assert_eq!(all.code, 3, "{case}");
        let passed = all.json();
        let passed = get(&passed, &["passed_over"]).as_array().unwrap();
        assert_eq!(text(&passed[0], &["code"]), "ws/cannot-tell", "{case}");
        assert!(text(&passed[0], &["message"]).contains(&gone_disk));
        assert_eq!(gone(&before, &store_bytes(&p.root)), [""; 0], "{case}");
        // The way that is printed settles it: then it is the project's own.
        let adopted = pasted_as(&p, &p.root, &out.stderr, "ckpt ws adopt ", "");
        assert_eq!(adopted.code, 0, "{}", adopted.stderr);
        refuses_its_own(&p, &p.root, state);
    }
}

/// A record of ckpt 0.1.0 names no store, and nothing is left of the tree. Where a
/// copy of the store is in the repository, the project itself looks like the copy
/// when its store is in a folder of the repository or outside of it. It keeps its
/// record, and so does the copy.
#[test]
fn a_project_of_an_older_ckpt_is_not_taken_for_a_copy() {
    for inside in [true, false] {
        let kind = if inside {
            Kind::Subfolder
        } else {
            Kind::Repository
        };
        let tag = format!("forget-older-{inside}");
        let p = Project::with(&tag, kind, State::Reclaimed);
        p.made_by_an_older_ckpt();
        let at_the_top = p.w.proj().join(".checkpoints");
        // The project, and what gives its commands its store.
        let (own, root) = if inside {
            fs::remove_dir_all(&at_the_top).unwrap();
            copy_all(&p.root.join(".checkpoints"), &at_the_top);
            (p.root.join(".checkpoints"), p.root.clone())
        } else {
            let own = p.w.base.join("stores").join("own");
            fs::create_dir_all(own.parent().unwrap()).unwrap();
            copy_all(&at_the_top, &own);
            (own, p.w.base.clone())
        };
        let store = format!("--store={}", own.display());
        let run = |args: &[&str]| p.run(&root, &[], &[args, &[&store]].concat());
        let has = |store: &Path| support::names(&store.join("workspaces"));
        let before = (has(&own), has(&at_the_top));

        let out = run(&["ws", "forget", "agent", "--yes"]);
        let case = format!("inside: {inside}: {}{}", out.stdout, out.stderr);
        assert_eq!(out.code_word(), "ws/cannot-tell", "{case}");
        assert_eq!(out.code, 3, "{case}");
        let all = run(ALL);
        assert_eq!(all.code, 3, "{case}");
        let all = all.json();
        assert!(get(&all, &["workspaces"]).as_array().unwrap().is_empty());
        if inside {
            let out = p.run(&p.w.proj(), &[], &["ws", "forget", "agent", "--yes"]);
            assert_ne!(out.code, 0, "{case}");
        }
        assert_eq!((has(&own), has(&at_the_top)), before, "{case}");

        // What deletes is refused as what it is, and the owner's word settles it.
        let restore = ["ws", "restore", "agent", "--yes"];
        let refused = run(&restore);
        assert_eq!(refused.code_word(), "ws/cannot-tell", "{}", refused.stderr);
        let adopted = pasted_as(&p, &root, &refused.stderr, "ckpt ws adopt ", "");
        assert_eq!(adopted.code, 0, "{}", adopted.stderr);
        let out = run(&restore);
        assert_eq!(out.code, 0, "{}", out.stderr);
        let out = run(&["ws", "forget", "agent", "--yes"]);
        assert_eq!(out.code_word(), "ws/own-workspace", "{}", out.stderr);
    }
}

/// The saved files are in two checkpoints of the head, and `restore-files` of the
/// head gives the last one.
#[test]
fn a_split_rescue_is_told_as_one() {
    let p = Project::with("forget-split", Kind::Repository, State::Reclaimed);
    let whole = p.ok(&p.root, &["ws", "forget", "--all-foreign", "--json"]);
    assert!(!whole.stdout.contains("split_rescue"));
    let copy = p.copy();
    let first = "a".repeat(64);
    let listed = std::cell::RefCell::new(Vec::new());
    edit_record(&copy, |record| {
        let mut info = get_object(record, "reclaim");
        let parts = get(&info.clone().into(), &["rescue_checkpoints"]).clone();
        let last = parts.as_array().unwrap().last().unwrap().clone();
        let parts = vec![first.as_str().into(), last];
        *listed.borrow_mut() = parts.clone();
        info.set(
            "rescue_checkpoints",
            checkpoint_format::JsonValue::Array(parts),
        );
        record.set("reclaim", info.into());
    });
    let says = |said: &str| {
        assert!(said.contains("several checkpoints"), "{said}");
        assert!(said.contains(&first[..12]), "{said}");
        assert!(said.contains("ckpt log ws-"), "{said}");
    };
    says(&p.ok(&copy, &["ws", "forget", "agent"]).stdout);
    let refused = p.run(&copy, &[], &["ws", "restore", "agent", "--yes"]);
    assert_eq!(refused.code_word(), "ws/other-store", "{}", refused.stderr);
    says(&refused.stderr);
    let done = p.ok(&copy, FORGET).json();
    let row = &get(&done, &["workspaces"]).as_array().unwrap()[0];
    let split = get(row, &["split_rescue"]);
    says(text(split, &["said"]));
    let told = get(split, &["checkpoints"]).as_array().unwrap();
    assert_eq!(told, listed.borrow().as_slice());

    // An older ckpt noted that it is split, and not over which.
    let copy = p.copy();
    edit_record(&copy, |record| {
        let mut info = get_object(record, "reclaim");
        info.remove("rescue_checkpoints");
        let note = "files changed after the rescue was verified and a delete was under way";
        info.set("note", note.into());
        record.set("reclaim", info.into());
    });
    let shown = p.ok(&copy, &["ws", "forget", "agent"]).stdout;
    assert!(shown.contains("several checkpoints"), "{shown}");
}

/// A copy with two workspaces of the first project and one of its own, and a record
/// that cannot be read.
#[test]
fn all_foreign_passes_over_the_rest_and_goes_on() {
    let p = Project::with("forget-all", Kind::Repository, State::Reclaimed);
    let second = p.w.base.join("ws/second");
    let at = second.to_str().unwrap();
    p.ok(&p.root, &["ws", "new", "second", "--path", at]);
    let copy = p.copy();
    let mine = p.w.base.join("ws-of-the-copy");
    let at = mine.to_str().unwrap();
    p.ok(&copy, &["ws", "new", "mine", "--path", at]);
    let first = p.bytes();
    let damaged = copy.join(".checkpoints/workspaces/ws-00000000000000ff.json");
    fs::write(&damaged, "torn").unwrap();
    let out = p.run(&copy, &[], ALL);
    assert_eq!(out.code, 3, "{}", out.stderr);
    let done = out.json();
    assert_eq!(get(&done, &["workspaces"]).as_array().unwrap().len(), 2);
    let passed = get(&done, &["passed_over"]).as_array().unwrap();
    assert!(text(&passed[0], &["what"]).contains("ws-00000000000000ff"));
    assert_eq!(records(&copy).len(), 2, "its own, and the torn one");
    assert!(damaged.exists());
    fs::remove_file(&damaged).unwrap();
    let again = p.ok(&copy, &["ws", "forget", "--all-foreign", "--yes"]);
    assert!(
        again.stdout.contains("nothing to forget"),
        "{}",
        again.stdout
    );
    assert!(p.bytes() == first);
    p.ok(&copy, &["ws", "save", "mine"]);
    // The name is free again.
    let next = p.w.base.join("ws-of-the-copy-2");
    let at = next.to_str().unwrap();
    p.ok(
        &copy,
        &["ws", "new", "second", "--branch", "another", "--path", at],
    );
}

/// When `gc` closes a head, as `ws forget` says it, is when it does: without the
/// record as with it.
#[test]
fn it_says_when_a_collection_takes_what_is_kept() {
    let p = Project::with("forget-gc", Kind::Repository, State::Reclaimed);
    let second = p.w.base.join("ws/second");
    let at = second.to_str().unwrap();
    p.ok(&p.root, &["ws", "new", "second", "--path", at]);
    write(&second, "work.txt", "only saved\n");
    p.ok(&p.root, &["ws", "save", "second"]);
    let copy = p.copy();
    let doc = p.ok(&copy, &["ws", "forget", "--all-foreign", "--json"]);
    let doc = doc.json();
    let rows = get(&doc, &["workspaces"]).as_array().unwrap();
    let closes = |name: &str| {
        let mut rows = rows.iter();
        let row = rows.find(|row| text(row, &["workspace", "name"]) == name);
        let kept = get(row.unwrap(), &["kept"]).as_array().unwrap();
        let at = get(&kept[0], &["gc_closes_at"]).as_str().map(str::to_owned);
        (text(&kept[0], &["head"]).to_owned(), at)
    };
    let (head, at) = closes("agent");
    let (saved, never) = closes("second");
    assert_eq!(never, None);
    let at = checkpoint_format::parse_iso_ms_utc(&at.unwrap()).unwrap();
    let closed = |now: i64| {
        let now = now.to_string();
        let clock = [("CHECKPOINT_RS_NOW_MS", now.as_str())];
        let out = p.run(&copy, &clock, &["gc", "--dry-run"]);
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert!(!out.stdout.contains(&saved), "{}", out.stdout);
        out.stdout.contains(&head)
    };
    let look = || (closed(at - 1000), closed(at + 1000));
    assert_eq!(look(), (false, true));
    p.ok(&copy, ALL);
    assert_eq!(look(), (false, true));
}

/// The refusal names the command, and it works as it is printed.
#[test]
fn the_refusal_has_the_command() {
    let p = Project::with("forget it's $(id)", Kind::Repository, State::Ready);
    let copy = p.copy();
    let out = p.run(&copy, &[], &["ws", "save", "agent"]);
    assert_eq!(out.code_word(), "ws/other-store", "{}", out.stderr);
    let shown = pasted_as(&p, &copy, &out.stderr, "ckpt ws forget ", "");
    assert_eq!(shown.code, 0, "{}", shown.stderr);
    assert_eq!(records(&copy).len(), 1);
    // And so does the one that this prints in turn.
    let done = pasted_as(&p, &copy, &shown.stdout, "ckpt ws forget ", "");
    assert_eq!(done.code, 0, "{}", done.stderr);
    assert_eq!(records(&copy), [""; 0]);
}

/// Killed at each step with two to forget, it goes on when it is run again.
#[test]
fn a_run_that_is_killed_leaves_whole_records_and_is_run_again() {
    let mut killed = Vec::new();
    for (seam, left) in [
        ("ws-forget:judged-record-standing", 2),
        ("ws-forget:record-removed", 1),
    ] {
        let p = Project::with("forget-killed", Kind::Repository, State::Ready);
        let second = p.w.base.join("ws/second");
        let at = second.to_str().unwrap();
        p.ok(&p.root, &["ws", "new", "second", "--path", at]);
        let copy = p.copy();
        let first = p.bytes();
        let env = [
            ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
            ("CHECKPOINT_CRASH_AT", seam),
        ];
        let out = p.run(&copy, &env, ALL);
        let said = format!("{}{}", out.stdout, out.stderr);
        assert!(said.contains("CRASH-POINT"), "{seam}: {said}");
        assert_eq!(records(&copy).len(), left, "{seam}");
        let listed = p.ok(&copy, &["ws", "list", "--json"]).json();
        assert!(get(&listed, &["damaged"]).as_array().unwrap().is_empty());
        p.ok(&copy, ALL);
        assert_eq!(records(&copy), [""; 0], "{seam}");
        assert!(p.bytes() == first, "{seam}");
        killed.push(seam);
    }
    assert_eq!(checkpoint_format::seam::WS_FORGET_CRASH_POINTS, killed);
}

/// The first project goes away between the look and the removal: this one may be the
/// only one left that has the workspace.
#[test]
fn whose_it_is_is_asked_again_under_the_lock() {
    let p = Project::with("forget-late", Kind::Repository, State::Ready);
    let copy = p.copy();
    let (signal, release) = (p.w.base.join("signal"), p.w.base.join("release"));
    let mut command = p.w.ckpt_command(FORGET);
    command
        .current_dir(&copy)
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", "ws-owner:before-gate")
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
    fs::rename(&p.root, p.w.base.join("away")).unwrap();
    fs::write(&release, "go").unwrap();
    let out = child.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(said.contains("ws/own-workspace"), "{said}");
    assert_eq!(records(&copy).len(), 1);
}

/// A command of the copy that began while the workspace was its own is still at
/// work on it.
#[test]
fn a_workspace_that_a_command_is_at_work_on_is_not_forgotten() {
    let p = Project::with("forget-busy", Kind::Repository, State::Ready);
    let copy = p.copy();
    let id = records(&copy)[0].replace(".json", "");
    for verb in ["new", "reclaim", "recycle", "restore"] {
        let lock = format!(".checkpoints/workspaces/.{verb}-{id}.lock");
        let lock = fs::File::create(copy.join(lock)).unwrap();
        lock.lock().unwrap();
        let out = p.run(&copy, &[], &["ws", "forget", "agent", "--yes"]);
        assert_eq!(out.code_word(), "ws/busy", "{verb}: {}", out.stderr);
        assert_eq!(records(&copy).len(), 1, "{verb}");
        // It does not say that there was none.
        let all = ["ws", "forget", "--all-foreign", "--yes"];
        let out = p.run(&copy, &[], &all);
        assert_eq!(out.code, 1, "{verb}: {}", out.stdout);
        assert!(
            out.stdout.starts_with("nothing was forgotten"),
            "{}",
            out.stdout
        );
        assert!(out.stdout.contains("left alone: agent"), "{}", out.stdout);
    }
    // The locks are let go of, and their files stay.
    let locks = support::names(&copy.join(".checkpoints/workspaces")).len();
    p.ok(&copy, FORGET);
    let left = support::names(&copy.join(".checkpoints/workspaces"));
    assert_eq!(left.len(), locks - 1, "{left:?}");
}

#[test]
fn it_takes_one_workspace_or_all_foreign() {
    let p = Project::with("forget-usage", Kind::Repository, State::Ready);
    for args in [
        &["ws", "forget"][..],
        &["ws", "forget", "a", "b"],
        &["ws", "forget", "agent", "--all-foreign"],
    ] {
        let out = p.run(&p.root, &[], args);
        assert_eq!(out.code_word(), "cli/usage", "{args:?}: {}", out.stderr);
        assert_eq!(out.code, 2);
    }
}
