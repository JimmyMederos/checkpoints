//! `.checkpoints` copied into another worktree of the repository, so the copy
//! could recycle the workspaces that the first project released: it does not,
//! nor does it end a recycle that the first began (HAZARDS H199).

use super::*;

type Tree = Vec<(String, Entry)>;

/// The first project's tree, and everything in its store and the repository.
fn first(w: &World, tree: &Path) -> (Tree, Tree, String) {
    let proj = w.proj();
    let refs = w.git(&proj, &["for-each-ref"]);
    let marker = fs::read_to_string(tree.join(".checkpoint-workspace")).unwrap();
    (snapshot(tree), snapshot(&w.store()), refs + &marker)
}

/// Another worktree of the repository with a copy of the store.
fn copied(w: &World) -> std::path::PathBuf {
    let copy = w.base.join("copy");
    let at = copy.to_str().unwrap();
    w.git(&w.proj(), &["worktree", "add", "-q", "-b", "copy", at]);
    support::copy_all(&w.store(), &copy.join(".checkpoints"));
    copy
}

#[test]
fn a_copy_recycles_no_workspace_of_the_first_project() {
    if !sudo_ok("a_copy_recycles_no_workspace_of_the_first_project") {
        return;
    }
    let (w, _, c2) = setup("recycle-copied");
    let tree = w.ws("agent-1");
    let copy = copied(&w);
    let before = first(&w, &tree);
    let next = ["ws", "new", "next", "--rev", &c2, "--sudo-scan"];
    let named = [&next[..], &["--recycle-from", "agent-1"]].concat();
    let out = w.ckpt_in(&copy, &named);
    assert_eq!(out.code_word(), "ws/other-store", "{}", out.stderr);
    assert!(first(&w, &tree) == before);
    // By itself it takes none of them, and makes a new one.
    let auto = [&next[..], &["--recycle", "--json"]].concat();
    let out = w.ckpt_in(&copy, &auto);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("ws/other-store"), "{}", out.stdout);
    let (files, store, _) = first(&w, &tree);
    assert!(files == before.0 && store == before.1);
    // The first project still can.
    let out = ck(&w, &[&next[..3], &next[3..], &["--recycle"]].concat());
    assert_eq!(out.code, 1, "the branch `next` is the copy's now");
    let own = ["ws", "new", "own", "--rev", &c2, "--sudo-scan", "--recycle"];
    let out = ck(&w, &own);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(w.ws("own"), tree);
}

/// Nor one whose project cannot be found out: its disk may only be away.
#[test]
fn what_may_be_another_projects_is_not_recycled() {
    if !sudo_ok("what_may_be_another_projects_is_not_recycled") {
        return;
    }
    let (w, _, c2) = setup("recycle-unattached");
    let tree = w.ws("agent-1");
    let marker = tree.join(".checkpoint-workspace");
    // As JSON has them, which both files are.
    let own = w.store().to_str().unwrap().replace('\\', "\\\\");
    let read = fs::read_to_string(&marker).unwrap();
    assert!(read.contains(&own), "{read}");
    let away = if cfg!(windows) {
        r"Q:\ckpt-no-such-disk\proj\.checkpoints"
    } else {
        "/run/media/nobody/ckpt-no-such-disk/proj/.checkpoints"
    };
    let written = away.replace('\\', "\\\\");
    fs::write(&marker, read.replace(&own, &written)).unwrap();
    let file = w.store().join(format!("workspaces/{}.json", old_id(&w)));
    let record = fs::read_to_string(&file).unwrap();
    fs::write(&file, record.replace(&own, &written)).unwrap();
    let before = first(&w, &tree);
    let next = ["ws", "new", "next", "--rev", &c2, "--sudo-scan"];
    let out = ck(&w, &[&next[..], &["--recycle-from", "agent-1"]].concat());
    assert_eq!(out.code_word(), "ws/cannot-tell", "{}", out.stderr);
    assert!(out.stderr.contains(away), "{}", out.stderr);
    assert!(first(&w, &tree) == before);
}

#[test]
fn a_copy_ends_no_recycle_of_the_first_project() {
    if !sudo_ok("a_copy_ends_no_recycle_of_the_first_project") {
        return;
    }
    for seam in ["ws-recycle:intent-recorded", "ws-recycle:mid-clear"] {
        let (w, _, c2) = setup("recycle-copied-stopped");
        let tree = w.ws("agent-1");
        let own = ["ws", "new", "own", "--rev", &c2, "--sudo-scan", "--recycle"];
        let out = w.ckpt_crash(seam, &own);
        assert!(out.stdout.contains("CRASH-POINT"), "{}", out.stderr);
        let copy = copied(&w);
        let before = first(&w, &tree);
        for end in ["--continue", "--abandon"] {
            let out = w.ckpt_in(&copy, &["ws", "new", "own", end]);
            assert_eq!(out.code_word(), "ws/other-store", "{end}: {}", out.stderr);
            assert!(first(&w, &tree) == before, "{seam} {end}");
        }
        let out = ck(&w, &["ws", "new", "own", "--continue", "--sudo-scan"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert_eq!(state_of(&w, "own"), "ready");
    }
}

/// Both records of a recycle say whose they are, at every step of it, also where
/// the former workspace's was written by a ckpt that did not write that down: a
/// copy can forget the two, which takes nothing from the first project.
#[test]
fn a_copy_made_in_the_middle_of_a_recycle_forgets_both_workspaces() {
    if !sudo_ok("a_copy_made_in_the_middle_of_a_recycle_forgets_both_workspaces") {
        return;
    }
    let seams = checkpoint_format::seam::WS_RECYCLE_CRASH_POINTS.iter();
    // A step that only Unix has.
    for &seam in seams.filter(|seam| cfg!(unix) || **seam != "fs:aside-checked-before-unlink") {
        for (older, end) in [(false, "--continue"), (true, "--abandon")] {
            let at = format!("{seam}, older {older}, {end}");
            let (w, _, c2) = setup("recycle-copied-forget");
            let tree = w.ws("agent-1");
            if older {
                let file = w.store().join(format!("workspaces/{}.json", old_id(&w)));
                let record = fs::read(&file).unwrap();
                let record = checkpoint_format::parse_json_bytes(&record).unwrap();
                let mut record = record.into_object().unwrap();
                assert!(record.remove("store").is_some());
                let mut create = record.get("create").unwrap().clone().into_object().unwrap();
                assert!(create.remove("store").is_some());
                record.set("create", checkpoint_format::JsonValue::Object(create));
                let record = checkpoint_format::JsonValue::Object(record);
                fs::write(&file, checkpoint_format::canonical_bytes(&record).unwrap()).unwrap();
            }
            kill(&w, seam, &c2);
            for record in w.records() {
                let store = text(&record, &["store"]);
                assert_eq!(Path::new(store), w.store(), "{at}");
            }
            let copy = copied(&w);
            let before = first(&w, &tree);
            let forget = ["ws", "forget", "--all-foreign", "--yes"];
            let out = w.ckpt_in(&copy, &forget);
            assert_eq!(out.code, 0, "{at}: {}{}", out.stdout, out.stderr);
            let left = fs::read_dir(copy.join(".checkpoints/workspaces")).unwrap();
            let left = left.map(|entry| entry.unwrap().file_name().into_string().unwrap());
            let left: Vec<String> = left
                .filter(|name| name.starts_with("ws-") && name.ends_with(".json"))
                .collect();
            assert_eq!(left, Vec::<String>::new(), "{at}: {}", out.stdout);
            assert!(first(&w, &tree) == before, "{at}");
            // The first project's own are not for anyone to forget.
            let out = ck(&w, &["ws", "forget", "agent-2", "--yes"]);
            assert_ne!(out.code, 0, "{at}: {}", out.stdout);
            let mut args = vec!["ws", "new", "agent-2", end];
            args.extend((end == "--continue").then_some("--sudo-scan"));
            let out = ck(&w, &args);
            assert!(
                out.code == 0 || out.code_word() == "ws/recycle-abandon-done",
                "{at}: {}{}",
                out.stdout,
                out.stderr
            );
        }
    }
}
