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
        // Kept with what it may hold by now, like everywhere.
        let branch = s.w.git(&proj, &["branch", "--list", "agent"]);
        assert_eq!(
            branch.is_empty(),
            seam == "staged-private",
            "{seam}: {}",
            out.stdout
        );
    }
}

/// A new project was made where the moved one was: it has a store and a
/// repository there, and does not know the run.
#[test]
fn a_new_project_in_the_old_place_does_not_take_the_run() {
    for linked in [false, true] {
        for seam in ["staged-private", "published", "placed-recorded"] {
            for flag in ["--continue", "--abandon"] {
                let at = format!("linked {linked}, {seam}, {flag}");
                let (first, w) = match linked {
                    false => (None, World::new("project-new")),
                    true => {
                        let (first, w) = linked_project("project-new");
                        (Some(first), w)
                    }
                };
                let s = Stopped::in_world(w, seam, &[]);
                let now = moved(&s);
                if linked {
                    s.w.git(&now, &["worktree", "repair"]);
                }
                let root = s.w.proj();
                write(&root, "new.txt", "new\n");
                s.w.git(&root, &["init", "-q"]);
                let init = ["init", "--project", "new", "--root", root.to_str().unwrap()];
                let out = s.w.ckpt(&init);
                assert_eq!(out.code, 0, "{at}: {}", said(&out));
                let new = everything(&root);
                let out = s.w.ckpt_in(&now, &["ws", "new", "agent", flag]);
                let all = said(&out);
                if flag == "--continue" && !linked {
                    assert_eq!(out.code_word(), "ws/new-resume-changed", "{at}: {all}");
                    assert!(!all.contains("not this project's"), "{at}: {all}");
                } else {
                    assert_eq!(out.code, 0, "{at}: {all}");
                    assert!(!s.container.exists(), "{at}: {all}");
                    let list = s.w.git(&now, &["worktree", "list", "--porcelain"]);
                    assert!(!list.contains("locked"), "{at}: {list}");
                    let listed = s.w.ckpt_in(&now, &["ws", "list"]);
                    assert!(!listed.stdout.contains("CREATING"), "{}", said(&listed));
                }
                assert!(everything(&root) == new, "{at}: {all}");
                drop(first);
            }
        }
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
        s.edit_record(|create| {
            assert!(create.remove("store").is_some());
        });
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

/// The branch this run made is at another commit now: it is not taken.
#[test]
fn a_branch_that_moved_is_kept() {
    for seam in ["branch-made", "published"] {
        let s = Stopped::at("project-branch", seam, &[]);
        let there = || s.w.git(&s.w.proj(), &["rev-parse", "agent"]);
        s.w.git(&s.w.proj(), &["update-ref", "refs/heads/agent", "HEAD~1"]);
        let moved = there();
        s.refuses("ws/new-not-ours");
        let all = s.lets_go();
        assert_eq!(there(), moved, "{seam}");
        assert!(shell::starting(&all, "git -C ").is_empty(), "{seam}: {all}");
    }
}

/// Somebody has the branch checked out, whatever letters they gave it: a loose
/// reference is a file here, so `AGENT` is the same one.
#[test]
fn a_branch_that_somebody_has_is_not_taken() {
    for spelled in ["agent", "AGENT"] {
        let s = Stopped::at("project-branch-used", "branch-made", &[]);
        let theirs = s.w.base.join("theirs");
        s.w.git(
            &s.w.proj(),
            &["worktree", "add", "-q", theirs.to_str().unwrap(), spelled],
        );
        let head = s.w.git(&theirs, &["symbolic-ref", "HEAD"]);
        assert_eq!(head.trim(), format!("refs/heads/{spelled}"));
        s.refuses("ws/new-branch-in-use");
        let all = s.lets_go();
        assert!(s.has_branch(), "{spelled}: {all}");
        // Git would refuse it, so no command is told.
        assert!(
            shell::starting(&all, "git -C ").is_empty(),
            "{spelled}: {all}"
        );
    }
}

/// Copied inside its repository, a project that is one of its folders has the
/// same repository too.
#[test]
fn a_copy_of_a_subfolder_leaves_the_first_ones_run_alone() {
    for seam in ["staged-private", "published", "placing-recorded"] {
        let first = World::new("project-subfolder");
        let w = World {
            base: first.proj().join("sub"),
        };
        std::fs::create_dir_all(w.base.join("home")).unwrap();
        write(&w.proj(), "lib.rs", "pub fn lib() {}\n");
        first.git(&first.proj(), &["add", "-A"]);
        first.git(&first.proj(), &["commit", "-q", "-m", "a folder"]);
        let at = w.proj();
        let out = w.ckpt(&["init", "--project", "sub", "--root", at.to_str().unwrap()]);
        assert_eq!(out.code, 0, "{}", said(&out));
        let s = Stopped::in_world(w, seam, &[]);
        let copy = copied(&s);
        let parts = [first.proj().join(".git"), s.w.store(), s.container.clone()];
        let before = parts.each_ref().map(|part| everything(part));
        let run = |flag: &str| s.w.ckpt_in(&copy, &["ws", "new", "agent", flag]);
        let out = run("--continue");
        assert_eq!(out.code_word(), "ws/new-resume-changed", "{}", said(&out));
        let out = run("--abandon");
        let all = said(&out);
        assert_eq!(out.code, 0, "{seam}: {all}");
        let after = parts.each_ref().map(|part| everything(part));
        assert!(after == before, "{seam}: {all}");
        s.goes_on();
        s.is_exact();
    }
}

/// The name was an older workspace's that is gone: what a refusal says is about
/// the run, and names the commands that end it.
#[test]
fn an_older_workspace_of_that_name_is_not_meant() {
    let w = World::new("project-older");
    let out = w.ckpt(&["save"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    for branch in ["one", "two"] {
        w.new_ws(&["agent", "--branch", branch]);
        let out = w.ckpt(&["ws", "reclaim", "agent", "--yes", "--keep-branch"]);
        assert_eq!(out.code, 0, "{}", said(&out));
    }
    let gone = w.records();
    assert_eq!(gone.len(), 2);
    let out = w.ckpt_crash("ws-new:staged-private", &["ws", "new", "agent"]);
    assert!(out.stdout.contains("CRASH-POINT"), "{}", said(&out));
    std::fs::rename(w.proj().join(".git"), w.base.join("away.git")).unwrap();
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    let all = said(&out);
    assert_ne!(out.code, 0, "{all}");
    assert_eq!(shell::advised(&all, "--abandon").len(), 1, "{all}");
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
    let listed = said(&s.w.ckpt(&["ws", "list"]));
    assert!(listed.contains("ckpt on Linux"), "{listed}");
    assert!(!listed.contains("ckpt ws new"), "{listed}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), changed);
}

/// A name that Linux allows and no command of PowerShell can give.
#[test]
fn a_name_that_cannot_be_given_gets_no_command() {
    let s = Stopped::at("project-quoted", "published", &[]);
    let id = text(&s.w.records()[0], &["workspace_id"]).to_string();
    let file = s.w.store().join("workspaces").join(format!("{id}.json"));
    let mut record = s.w.records().pop().unwrap().into_object().unwrap();
    record.set("name", JsonValue::from("a\"b"));
    let bytes = checkpoint_format::canonical_bytes(&JsonValue::Object(record)).unwrap();
    std::fs::write(&file, bytes).unwrap();
    let listed = said(&s.w.ckpt(&["ws", "list"]));
    assert!(listed.contains("a\"b"), "{listed}");
    assert!(!listed.contains("ckpt ws new"), "{listed}");
    assert!(listed.contains("no double quote"), "{listed}");
}
