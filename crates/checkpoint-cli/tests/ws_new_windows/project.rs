//! The record names paths; the project it lies in can be another one by now.

use super::*;

/// `world.proj()` is renamed: the store went with it.
fn moved(s: &Stopped) -> PathBuf {
    let to = s.w.base.join("proj-moved");
    std::fs::rename(s.w.proj(), &to).unwrap();
    to
}

#[test]
fn a_project_that_was_moved_lets_go_where_it_is() {
    for seam in ["staged-private", "published", "placed-recorded"] {
        let s = Stopped::at("project-moved", seam, &[]);
        let placed = s.target.exists();
        let proj = moved(&s);
        let run = |flag: &str| s.w.ckpt_in(&proj, &["ws", "new", "agent", flag]);
        let out = run("--continue");
        assert_eq!(out.code_word(), "ws/new-resume-changed", "{}", said(&out));
        // The printed command names the store where it is now.
        let all = said(&out);
        let next = shell::advised(&all, "--abandon");
        assert!(shell::advised(&all, "--continue").is_empty(), "{all}");
        let out = shell::pasted(&s.w.base, next[0]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        assert_eq!(names(&proj.join(".git/ckpt-staging")), Vec::<String>::new());
        assert!(!s.container.exists(), "{seam}: {}", out.stdout);
        assert_eq!(s.target.exists(), placed, "{seam}: {}", out.stdout);
        let list = s.w.git(&proj, &["worktree", "list", "--porcelain"]);
        assert!(!list.contains("locked"), "{seam}: {list}");
        let branch = s.w.git(&proj, &["branch", "--list", "agent"]);
        assert_eq!(!branch.is_empty(), placed, "{seam}: {}", out.stdout);
    }
}

/// Every byte below `dir`, the store and the repository included.
fn everything(dir: &Path) -> Vec<(String, support::Entry)> {
    let mut all = snapshot(dir);
    if dir.join(".git").is_dir() {
        all.extend(snapshot(&dir.join(".git")));
    }
    // A command that looks may make an empty lock file.
    all.retain(|(path, _)| !path.ends_with(".lock"));
    all
}

/// A copy of the project of `s`, beside it.
fn copied(s: &Stopped) -> PathBuf {
    let copy = s.w.base.join("copy");
    let out = Command::new("robocopy")
        .args([&s.w.proj(), &copy])
        .args(["/E", "/COPY:DAT", "/NFL", "/NDL", "/NJH", "/NP"])
        .output()
        .unwrap();
    assert!(out.status.code().unwrap_or(99) < 8, "{out:?}");
    copy
}

/// The project `<base>/two/proj`, a linked worktree of another one, with a
/// store of its own.
fn linked_project(tag: &str) -> (World, World) {
    let first = World::new(tag);
    let w = World {
        base: first.base.join("two"),
    };
    std::fs::create_dir_all(w.base.join("home")).unwrap();
    let proj = w.proj();
    let at = proj.to_str().unwrap();
    first.git(&first.proj(), &["worktree", "add", "-q", "-b", "two", at]);
    let out = w.ckpt(&["init", "--project", "two", "--root", at]);
    assert_eq!(out.code, 0, "{}", said(&out));
    (first, w)
}

/// A copy of a project that is a linked worktree has the same repository: only
/// the store tells them apart.
#[test]
fn a_copy_of_a_linked_worktree_leaves_the_first_ones_run_alone() {
    for seam in ["staged-private", "published", "placing-recorded"] {
        let (first, w) = linked_project("project-linked");
        let s = Stopped::in_world(w, seam, &[]);
        let copy = copied(&s);
        let parts = [first.proj(), s.w.proj(), s.container.clone()];
        let before = parts.each_ref().map(|part| everything(part));
        let run = |flag: &str| s.w.ckpt_in(&copy, &["ws", "new", "agent", flag]);
        let out = run("--continue");
        assert_eq!(out.code_word(), "ws/new-resume-changed", "{}", said(&out));
        let store = s.w.store();
        assert!(
            said(&out).contains(store.to_str().unwrap()),
            "{}",
            said(&out)
        );
        let out = run("--abandon");
        let all = said(&out);
        assert_eq!(out.code, 0, "{seam}: {all}");
        let after = parts.each_ref().map(|part| everything(part));
        assert!(after == before, "{seam}: {all}");
        let listed = s.w.ckpt_in(&copy, &["ws", "list"]);
        assert!(!listed.stdout.contains("CREATING"), "{}", listed.stdout);
        s.goes_on();
        s.is_exact();
    }
}

/// The record of an older ckpt does not name its store: the repository alone
/// says whose the run is. A rewrite by this one keeps the name where it is.
#[test]
fn a_record_that_names_no_store_is_finished_as_well() {
    for flag in ["--continue", "--abandon"] {
        let s = Stopped::at("project-no-store", "published", &[]);
        let id = text(&s.w.records()[0], &["workspace_id"]).to_string();
        let file = s.w.store().join("workspaces").join(format!("{id}.json"));
        let record = std::fs::read_to_string(&file).unwrap();
        let mut value = checkpoint_format::parse_json(&record)
            .unwrap()
            .into_object()
            .unwrap();
        let mut create = get(&s.w.records()[0], &["create"])
            .clone()
            .into_object()
            .unwrap();
        assert!(create.remove("store").is_some(), "{record}");
        value.set("create", JsonValue::Object(create));
        let bytes = checkpoint_format::canonical_bytes(&JsonValue::Object(value)).unwrap();
        std::fs::write(&file, bytes).unwrap();
        if flag == "--continue" {
            s.goes_on();
            s.is_exact();
        } else {
            s.lets_go();
            s.nothing_left();
        }
    }
    let s = Stopped::at("project-store-kept", "published", &[]);
    let store = |s: &Stopped| text(&s.w.records()[0], &["create", "store"]).to_string();
    let began = store(&s);
    s.goes_on();
    assert_eq!(store(&s), began);
    for args in [["ws", "release", "agent"], ["ws", "verify", "agent"]] {
        let out = s.w.ckpt(&args);
        assert_eq!(out.code, 0, "{args:?}: {}", said(&out));
        assert_eq!(store(&s), began, "{args:?}");
    }
}

/// A copy of the project has the record too. The run is the first one's: the
/// copy leaves it alone, and the first one finishes it.
#[test]
fn a_copy_of_the_project_leaves_the_first_ones_run_alone() {
    for seam in ["staged-private", "published", "placing-recorded"] {
        let s = Stopped::at("project-copied", seam, &[]);
        let copy = copied(&s);
        let before = (everything(&s.w.proj()), everything(&s.container));
        let run = |flag: &str| s.w.ckpt_in(&copy, &["ws", "new", "agent", flag]);
        let out = run("--continue");
        assert_eq!(out.code_word(), "ws/new-resume-changed", "{}", said(&out));
        let out = run("--abandon");
        let all = said(&out);
        assert_eq!(out.code, 0, "{seam}: {all}");
        assert!(all.contains(s.container.to_str().unwrap()), "{all}");
        assert!(!all.contains("Remove-Item"), "{all}");
        assert_eq!(
            (everything(&s.w.proj()), everything(&s.container)),
            before,
            "{seam}: {all}"
        );
        let listed = s.w.ckpt_in(&copy, &["ws", "list"]);
        assert!(!listed.stdout.contains("CREATING"), "{}", listed.stdout);
        let list = s.w.git(&copy, &["worktree", "list", "--porcelain"]);
        assert!(!list.contains("locked"), "{seam}: {list}");
        assert_eq!(names(&copy.join(".git/ckpt-staging")), Vec::<String>::new());
        s.goes_on();
        s.is_exact();
    }
}

/// The record of another system, whose paths are nothing here.
#[test]
fn a_run_of_another_system_is_only_forgotten() {
    let s = Stopped::at("project-linux", "published", &[]);
    let id = text(&s.w.records()[0], &["workspace_id"]).to_string();
    let file = s.w.store().join("workspaces").join(format!("{id}.json"));
    let mut record = std::fs::read_to_string(&file).unwrap();
    let here = s.w.base.to_str().unwrap().replace('\\', "\\\\");
    record = record.replace(&here, "/home/me").replace("\\\\", "/");
    std::fs::write(&file, record).unwrap();
    let before = snapshot(&s.container);
    let out = s.run("--continue");
    assert_eq!(out.code_word(), "ws/new-resume-changed", "{}", said(&out));
    assert!(said(&out).contains("another system"), "{}", said(&out));
    let all = s.lets_go();
    assert!(all.contains("/home/me/proj.ws/slot-01"), "{all}");
    assert_eq!(snapshot(&s.container), before);
}

/// `.git` was removed, and a new repository made in its place.
#[test]
fn another_repository_in_the_projects_place() {
    let s = Stopped::at("project-new-repo", "staged-private", &[]);
    std::fs::rename(s.w.proj().join(".git"), s.w.base.join("old.git")).unwrap();
    s.w.git(&s.w.proj(), &["init", "-q", "-b", "main"]);
    // The path is the same, and nothing of the run is in it: the commit is
    // not there to build from.
    s.refuses("ws/new-git-unanswered");
    let all = s.lets_go();
    assert!(s.container.exists(), "not compared, so kept: {all}");
    assert!(all.contains(s.container.to_str().unwrap()), "{all}");
}

/// The branch name of the revision moved on: the workspace is made where the
/// run planned it, and says so.
#[test]
fn a_revision_that_moved_is_told() {
    let s = Stopped::at("project-rev", "published", &[]);
    write(&s.w.proj(), "three.txt", "third\n");
    s.w.git(&s.w.proj(), &["add", "-A"]);
    s.w.git(&s.w.proj(), &["commit", "-q", "-m", "three"]);
    let all = s.goes_on();
    assert!(all.contains("\"HEAD\" is at "), "{all}");
    s.is_exact();
}

/// The branch this run made is at another commit now: it is not taken, and not
/// removed.
#[test]
fn a_branch_that_moved_is_kept() {
    for seam in ["branch-made", "published"] {
        let s = Stopped::at("project-branch", seam, &[]);
        let there = || s.w.git(&s.w.proj(), &["rev-parse", "agent"]);
        s.w.git(&s.w.proj(), &["update-ref", "refs/heads/agent", "HEAD~1"]);
        let moved = there();
        s.refuses("ws/new-not-ours");
        s.lets_go();
        assert_eq!(there(), moved, "{seam}");
        // Moved away and back: somebody used it.
        let s = Stopped::at("project-branch-back", seam, &[]);
        for to in ["HEAD~1", "HEAD"] {
            s.w.git(&s.w.proj(), &["update-ref", "refs/heads/agent", to]);
        }
        let all = s.lets_go();
        assert!(s.has_branch(), "{seam}: {all}");
        assert!(all.contains("is kept: its log shows more"), "{seam}: {all}");
        // Checked out somewhere else.
        let s = Stopped::at("project-branch-used", "branch-made", &[]);
        let theirs = s.w.base.join("theirs");
        s.w.git(
            &s.w.proj(),
            &["worktree", "add", "-q", theirs.to_str().unwrap(), "agent"],
        );
        s.refuses("ws/new-branch-in-use");
        let all = s.lets_go();
        assert!(s.has_branch(), "{all}");
        // No log: nothing says who made it.
        let s = Stopped::at("project-branch-no-log", "branch-made", &[]);
        std::fs::remove_file(s.w.proj().join(".git/logs/refs/heads/agent")).unwrap();
        let all = s.lets_go();
        assert!(s.has_branch(), "{all}");
        assert!(all.contains("no log"), "{all}");
    }
}

/// A recycle began on Linux: Windows neither finishes nor undoes it.
#[test]
fn an_interrupted_recycle_is_left_to_linux() {
    let s = Stopped::at("project-recycle", "staged-private", &[]);
    let id = text(&s.w.records()[0], &["workspace_id"]).to_string();
    let file = s.w.store().join("workspaces").join(format!("{id}.json"));
    let record = std::fs::read_to_string(&file).unwrap();
    let changed = record.replace("\"method\":\"git\"", "\"method\":\"recycle\"");
    let changed = changed.replace("\"method\": \"git\"", "\"method\": \"recycle\"");
    assert_ne!(changed, record);
    std::fs::write(&file, &changed).unwrap();
    for flag in ["--continue", "--abandon"] {
        let out = s.run(flag);
        assert_eq!(out.code_word(), "ws/recycling", "{}", said(&out));
        assert!(said(&out).contains("ckpt on Linux"), "{}", said(&out));
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), changed);
}
