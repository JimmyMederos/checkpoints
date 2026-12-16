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
    let out = std::process::Command::new("cp")
        .arg("-a")
        .args([w.store(), copy.join(".checkpoints")])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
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
    let own = w.store().to_str().unwrap().to_string();
    let read = fs::read_to_string(&marker).unwrap();
    assert!(read.contains(&own), "{read}");
    let away = "/run/media/nobody/ckpt-no-such-disk/proj/.checkpoints";
    fs::write(&marker, read.replace(&own, away)).unwrap();
    let file = w.store().join(format!("workspaces/{}.json", old_id(&w)));
    let record = fs::read_to_string(&file).unwrap();
    fs::write(&file, record.replace(&own, away)).unwrap();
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
