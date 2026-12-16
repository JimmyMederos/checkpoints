//! An unfinished `ws new` whose project is another one by now: copied, moved, or
//! reached by another path. The record names paths, and only the project that
//! began the run may act on what is there. (Windows: `ws_new_windows/project.rs`;
//! docs/HAZARDS.md W55, H198)
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_new_support.rs"]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_format::JsonValue;
use support::{get, names, snapshot, text, Entry, Out, World};

/// From the first step that leaves something to the last one of the run.
const SEAMS: [&str; 5] = [
    "intent-recorded",
    "staged-private",
    "published",
    "placing-recorded",
    "placed-recorded",
];

fn said(out: &Out) -> String {
    format!("{}{}", out.stdout, out.stderr)
}

/// A `ws new agent` that was killed, and where its parts are.
struct Stopped {
    w: World,
    target: PathBuf,
    container: PathBuf,
    private: PathBuf,
}

impl Stopped {
    /// `fast`: from the store, else Git checks out.
    fn at(w: World, seam: &str, fast: bool) -> Stopped {
        if !fast {
            w.git(&w.proj(), &["config", "core.autocrlf", "true"]);
        }
        let out = w.ckpt_crash(&format!("ws-new:{seam}"), &["ws", "new", "agent"]);
        assert!(out.stdout.contains("CRASH-POINT"), "{seam}: {}", said(&out));
        let record = w.records().pop().expect("a record");
        let method = text(&record, &["create", "method"]);
        assert_eq!(method, if fast { "fast" } else { "git" });
        let path = |keys: &[&str]| PathBuf::from(text(&record, keys));
        Stopped {
            target: path(&["path"]),
            container: path(&["create", "staging"]),
            private: path(&["create", "register", "private"]),
            w,
        }
    }

    fn goes_on(&self, at: &str) {
        let out = self.w.ckpt(&["ws", "new", "agent", "--continue"]);
        assert_eq!(out.code, 0, "{at}: {}", said(&out));
        let status = self.w.git(&self.target, &["status", "--porcelain"]);
        assert_eq!(status, "", "{at}");
        assert!(!self.container.exists(), "{at}");
        assert!(!self.private.exists(), "{at}");
    }
}

fn verb(w: &World, project: &Path, flag: &str) -> Out {
    w.ckpt_in(project, &["ws", "new", "agent", flag])
}

/// Every byte below `dir`, the store and the repository included.
fn everything(dir: &Path) -> Vec<(String, Entry)> {
    let mut all = snapshot(dir);
    if dir.join(".git").is_dir() {
        all.extend(snapshot(&dir.join(".git")));
    }
    // A command that looks may make an empty lock file.
    all.retain(|(path, _)| !path.ends_with(".lock"));
    all
}

/// The project `from`, copied with everything in it.
fn copied(from: &Path, to: &Path) {
    let out = Command::new("cp").arg("-a").args([from, to]).output();
    assert!(out.unwrap().status.success());
}

/// `copy`, of the project of `s`, refuses to go on with the run and drops it,
/// and nothing of `parts` changes.
fn lets_go_of_the_record_alone(s: &Stopped, copy: &Path, parts: &[PathBuf], at: &str) {
    let mut parts = parts.to_vec();
    parts.extend([s.container.clone(), s.target.clone()]);
    parts.retain(|part| part.exists());
    let all_of_it = || parts.iter().map(|p| everything(p)).collect::<Vec<_>>();
    let before = all_of_it();
    let out = verb(&s.w, copy, "--continue");
    let all = said(&out);
    assert_eq!(out.code_word(), "ws/new-resume-changed", "{at}: {all}");
    assert!(all.contains("--abandon"), "{at}: {all}");
    let out = verb(&s.w, copy, "--abandon");
    let all = said(&out);
    assert_eq!(out.code, 0, "{at}: {all}");
    assert!(!all.contains("rm -rf"), "{at}: {all}");
    assert!(all_of_it() == before, "{at}: {all}");
    let listed = s.w.ckpt_in(copy, &["ws", "list"]);
    assert!(
        !listed.stdout.contains("CREATING"),
        "{at}: {}",
        said(&listed)
    );
}

#[test]
fn a_copy_of_the_project_leaves_the_first_ones_run_alone() {
    for fast in [true, false] {
        for seam in &SEAMS {
            let at = format!("{seam}, fast {fast}");
            let s = Stopped::at(World::new("project-copied"), seam, fast);
            let copy = s.w.base.join("copy");
            copied(&s.w.proj(), &copy);
            lets_go_of_the_record_alone(&s, &copy, &[s.w.proj()], &at);
            // The copy of the registration is let go of too.
            let list = s.w.git(&copy, &["worktree", "list", "--porcelain"]);
            assert!(!list.contains("locked"), "{at}: {list}");
            let staged = copy.join(".git/ckpt-staging");
            assert!(!staged.exists() || names(&staged).is_empty(), "{at}");
            s.goes_on(&at);
        }
    }
}

/// Where the repository of a project can be, other than in it.
const ELSEWHERE: [&str; 3] = ["a linked worktree", "a git dir of its own", "a subfolder"];

/// A project that is `what`, and the first one, which has its repository.
fn elsewhere(what: &str) -> (World, World) {
    let first = World::new("project-elsewhere");
    if what == "a git dir of its own" {
        let git = first.base.join("git");
        let git = format!("--separate-git-dir={}", git.display());
        first.git(&first.proj(), &["init", "-q", &git]);
        let same = World {
            base: first.base.clone(),
        };
        return (first, same);
    }
    let base = match what {
        "a subfolder" => first.proj().join("in"),
        _ => first.base.join("two"),
    };
    let w = World { base };
    fs::create_dir_all(w.base.join("home")).unwrap();
    let proj = w.proj();
    let at = proj.to_str().unwrap();
    if what == "a subfolder" {
        support::write(&proj, "inner.txt", "inner\n");
        first.git(&first.proj(), &["add", "in/proj/inner.txt"]);
        first.git(&first.proj(), &["commit", "-q", "-m", "inner"]);
    } else {
        first.git(&first.proj(), &["worktree", "add", "-q", "-b", "two", at]);
    }
    let out = w.ckpt(&["init", "--project", "two", "--root", at]);
    assert_eq!(out.code, 0, "{}", said(&out));
    (first, w)
}

/// A copy of a project whose repository is not in it has the same repository:
/// only the store tells them apart.
#[test]
fn a_copy_with_the_same_repository_leaves_the_first_ones_run_alone() {
    for what in ELSEWHERE {
        for seam in &SEAMS {
            let at = format!("{what}, {seam}");
            let (first, w) = elsewhere(what);
            let s = Stopped::at(w, seam, is_read_by_ckpt(what));
            let copy = match what {
                "a subfolder" => first.proj().join("in/copy"),
                _ => s.w.base.join("copy"),
            };
            copied(&s.w.proj(), &copy);
            lets_go_of_the_record_alone(&s, &copy, &[s.w.proj(), repository(&first, what)], &at);
            let out = s.w.ckpt(&["ws", "new", "agent", "--continue"]);
            assert_eq!(out.code, 0, "{at}: {}", said(&out));
            assert!(!s.container.exists() && !s.private.exists(), "{at}");
            // The same world twice: only one of them removes it.
            std::mem::forget((what == "a git dir of its own").then_some(first));
        }
    }
}

/// ckpt reads the repository itself there; else Git checks out.
fn is_read_by_ckpt(what: &str) -> bool {
    matches!(what, "the project" | "a linked worktree")
}

fn repository(first: &World, what: &str) -> PathBuf {
    match what {
        "a git dir of its own" => first.base.join("git"),
        _ => first.proj().join(".git"),
    }
}

/// Files of a copy can be the very ones of the first project (`cp -al`): none of
/// them is written in.
#[test]
fn a_copy_of_hard_links_leaves_the_first_ones_run_alone() {
    for seam in &SEAMS {
        let s = Stopped::at(World::new("project-hard"), seam, true);
        let copy = s.w.base.join("copy");
        let out = Command::new("cp")
            .arg("-al")
            .args([&s.w.proj(), &copy])
            .output();
        assert!(out.unwrap().status.success());
        lets_go_of_the_record_alone(&s, &copy, &[s.w.proj()], seam);
        s.goes_on(seam);
    }
}

/// The project that began the run has let go of it, and kept what was somebody's:
/// a copy with the same repository has no say in that.
#[test]
fn what_the_first_project_kept_is_kept_by_a_copy() {
    let (_first, w) = elsewhere("a linked worktree");
    let s = Stopped::at(w, "published", true);
    let copy = s.w.base.join("copy");
    copied(&s.w.proj(), &copy);
    let readme = s.container.join("tree/README.md");
    fs::write(&readme, "the pro").unwrap();
    for project in [s.w.proj(), copy] {
        let out = verb(&s.w, &project, "--abandon");
        assert_eq!(out.code, 0, "{}", said(&out));
        assert_eq!(fs::read(&readme).unwrap(), b"the pro", "{}", said(&out));
    }
}

/// A project was moved, and a new one made where it was: that one has a store
/// and a repository there, and does not know the run.
#[test]
fn a_new_project_in_the_old_place_does_not_take_the_run() {
    for what in ["the project", "a linked worktree"] {
        for seam in &SEAMS {
            for flag in ["--continue", "--abandon"] {
                let at = format!("{what}, {seam}, {flag}");
                // (The first of the two is kept until the end: it has the files.)
                let (first, w) = match what {
                    "the project" => (None, World::new("project-new")),
                    _ => {
                        let (first, w) = elsewhere(what);
                        (Some(first), w)
                    }
                };
                let s = Stopped::at(w, seam, true);
                let now = s.w.base.join("moved");
                fs::rename(s.w.proj(), &now).unwrap();
                if first.is_some() {
                    s.w.git(&now, &["worktree", "repair"]);
                }
                support::write(&s.w.proj(), "new.txt", "new\n");
                s.w.git(&s.w.proj(), &["init", "-q"]);
                let root = s.w.proj();
                let init = ["init", "--project", "new", "--root", root.to_str().unwrap()];
                let out = s.w.ckpt(&init);
                assert_eq!(out.code, 0, "{at}: {}", said(&out));
                let new = everything(&root);
                let out = verb(&s.w, &now, flag);
                let all = said(&out);
                if flag == "--continue" && what == "the project" {
                    // Its repository is another place now, as after any move.
                    assert_eq!(out.code_word(), "ws/new-resume-changed", "{at}: {all}");
                    assert!(!all.contains("not this project's"), "{at}: {all}");
                } else {
                    assert_eq!(out.code, 0, "{at}: {all}");
                    assert!(!s.container.exists(), "{at}: {all}");
                    let staged = now.join(".git/ckpt-staging");
                    assert!(!staged.exists() || names(&staged).is_empty(), "{at}: {all}");
                    assert!(!s.private.exists(), "{at}: {all}");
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

/// A store that was copied to the folder above the project is another one: that
/// the repository is below it says nothing once the run names its store.
#[test]
fn a_store_copied_to_the_folder_above_does_not_have_the_run() {
    for ended in [true, false] {
        let s = Stopped::at(World::new("project-above"), "published", true);
        copied(&s.w.store(), &s.w.base.join(".checkpoints"));
        if ended {
            // The project kept what is somebody's.
            fs::write(s.container.join("tree/README.md"), "the pro").unwrap();
            let out = verb(&s.w, &s.w.proj(), "--abandon");
            assert_eq!(out.code, 0, "{}", said(&out));
        } else {
            fs::remove_dir_all(s.w.store()).unwrap();
        }
        let look = || (everything(&s.w.proj()), snapshot(&s.container));
        let before = look();
        let out = verb(&s.w, &s.w.base, "--continue");
        let all = said(&out);
        assert_eq!(out.code_word(), "ws/new-resume-changed", "{ended}: {all}");
        let out = verb(&s.w, &s.w.base, "--abandon");
        let all = said(&out);
        assert_eq!(out.code, 0, "{ended}: {all}");
        assert!(all.contains("only this store's record"), "{ended}: {all}");
        assert!(look() == before, "{ended}: {all}");
    }
}

/// The store that began the run is there and cannot be looked at: whose the run
/// is cannot be told, so nothing that it names is touched.
#[test]
fn a_run_of_a_store_that_cannot_be_read_is_not_touched() {
    use std::os::unix::fs::PermissionsExt;
    let (first, w) = elsewhere("a linked worktree");
    let s = Stopped::at(w, "published", true);
    let copy = s.w.base.join("copy");
    copied(&s.w.proj(), &copy);
    let hide = |mode| {
        let mode = fs::Permissions::from_mode(mode);
        fs::set_permissions(s.w.proj(), mode).unwrap();
    };
    let before = (everything(&first.proj()), snapshot(&s.container));
    hide(0o000);
    if fs::metadata(s.w.store()).is_ok() {
        hide(0o755);
        eprintln!("SKIP: root reads every folder");
        return;
    }
    let refused = verb(&s.w, &copy, "--continue");
    let let_go = verb(&s.w, &copy, "--abandon");
    hide(0o755);
    let all = said(&refused);
    assert_eq!(refused.code_word(), "ws/new-resume-changed", "{all}");
    assert!(all.contains("cannot be told"), "{all}");
    assert_eq!(let_go.code, 0, "{}", said(&let_go));
    let after = (everything(&first.proj()), snapshot(&s.container));
    assert!(after == before, "{}", said(&let_go));
    s.goes_on("after it");
}

/// Git does not answer, and the project is a moved one, or a linked worktree whose
/// `.git` names nothing any more: the run ends, and its lock goes.
#[test]
fn a_run_ends_where_git_finds_no_repository() {
    for moved in [true, false] {
        let (first, w) = match moved {
            true => (None, World::new("project-moved-broken")),
            false => {
                let (first, w) = elsewhere("a linked worktree");
                (Some(first), w)
            }
        };
        let s = Stopped::at(w, "published", true);
        let mut now = s.w.proj();
        let (broken, with) = if moved {
            now = s.w.base.join("moved");
            fs::rename(s.w.proj(), &now).unwrap();
            (now.join(".git/config"), "[broken\n")
        } else {
            (now.join(".git"), "nothing that Git writes\n")
        };
        let whole = fs::read(&broken).unwrap();
        fs::write(&broken, with).unwrap();
        let out = verb(&s.w, &now, "--abandon");
        let all = said(&out);
        assert_eq!(out.code, 0, "{all}");
        fs::write(&broken, whole).unwrap();
        let list = s.w.git(&now, &["worktree", "list", "--porcelain"]);
        assert!(!list.contains("locked"), "moved {moved}: {list}: {all}");
        assert!(!s.private.exists(), "moved {moved}: {all}");
        let staged = now.join(".git/ckpt-staging");
        assert!(!staged.exists() || names(&staged).is_empty(), "{all}");
        drop(first);
    }
}

/// Git does not answer in the project: its settings are broken, or it takes the
/// repository for another account's. The run is still this project's: it waits,
/// and it can be let go of.
#[test]
fn a_run_ends_while_git_refuses_the_repository() {
    let whole = |first: &World| World {
        base: first.base.clone(),
    };
    for what in [
        "the project",
        "a linked worktree",
        "a git dir of its own",
        "a subfolder",
    ] {
        for broken in ["settings", "owner"] {
            for seam in ["staged-private", "published", "placed-recorded"] {
                let at = format!("{what}, {broken}, {seam}");
                let (first, w) = match what {
                    "the project" => {
                        let first = World::new("project-broken");
                        let same = whole(&first);
                        (first, same)
                    }
                    _ => elsewhere(what),
                };
                let s = Stopped::at(w, seam, is_read_by_ckpt(what));
                let config = repository(&first, what).join("config");
                let before = fs::read(&config).unwrap();
                let env = match broken {
                    "settings" => {
                        fs::write(&config, [&before[..], b"[broken\n"].concat()).unwrap();
                        vec![]
                    }
                    _ => {
                        // The machine's own settings may trust every folder
                        // (GitHub's runners do): an empty entry ends that.
                        let home = s.w.base.join("home");
                        fs::write(home.join(".gitconfig"), "[safe]\n\tdirectory =\n").unwrap();
                        vec![("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1".to_string())]
                    }
                };
                let record = s.w.records();
                let out = s.w.ckpt_env(&env, &["ws", "new", "agent", "--continue"]);
                let all = said(&out);
                assert_ne!(out.code, 0, "{at}: {all}");
                assert!(!all.contains("not this project's"), "{at}: {all}");
                assert_eq!(s.w.records(), record, "{at}: {all}");
                let out = s.w.ckpt_env(&env, &["ws", "new", "agent", "--abandon"]);
                let all = said(&out);
                assert_eq!(out.code, 0, "{at}: {all}");
                assert!(s.w.records().is_empty(), "{at}: {all}");
                assert!(!s.private.exists(), "{at}: {all}");
                // No lock outlives the record, and what could not be compared
                // is there and named.
                fs::write(&config, before).unwrap();
                let list = s.w.git(&s.w.proj(), &["worktree", "list", "--porcelain"]);
                assert!(!list.contains("locked"), "{at}: {list}");
                let kept = s.container.exists();
                assert!(
                    !kept || all.contains(s.container.to_str().unwrap()),
                    "{at}: {all}"
                );
                assert_eq!(s.target.exists(), seam == "placed-recorded", "{at}: {all}");
                std::mem::forget(
                    matches!(what, "the project" | "a git dir of its own").then_some(first),
                );
            }
        }
    }
}

#[test]
fn a_project_that_was_moved_lets_go_where_it_is() {
    for fast in [true, false] {
        for seam in &SEAMS {
            let at = format!("{seam}, fast {fast}");
            let s = Stopped::at(World::new("project-moved"), seam, fast);
            let placed = s.target.exists();
            let now = s.w.base.join("proj-moved");
            fs::rename(s.w.proj(), &now).unwrap();
            let out = verb(&s.w, &now, "--continue");
            assert_eq!(out.code_word(), "ws/new-resume-changed", "{}", said(&out));
            let out = verb(&s.w, &now, "--abandon");
            let all = said(&out);
            assert_eq!(out.code, 0, "{at}: {all}");
            let public = matches!(*seam, "placing-recorded" | "placed-recorded");
            assert!(!s.container.exists(), "{at}: {all}");
            assert_eq!(s.target.exists(), placed || public, "{at}: {all}");
            let staged = now.join(".git/ckpt-staging");
            assert!(!staged.exists() || names(&staged).is_empty(), "{at}: {all}");
            let list = s.w.git(&now, &["worktree", "list", "--porcelain"]);
            assert!(!list.contains("locked"), "{at}: {list}");
            let listed = s.w.ckpt_in(&now, &["ws", "list"]);
            assert!(
                !listed.stdout.contains("CREATING"),
                "{at}: {}",
                said(&listed)
            );
        }
    }
}

/// The same project by another path: it was not copied.
#[test]
fn a_project_behind_a_link_goes_on() {
    for flag in ["--continue", "--abandon"] {
        for seam in &SEAMS {
            let w = World::new("project-link");
            let s = Stopped::at(w, seam, true);
            let link = s.w.base.join("by-a-link");
            std::os::unix::fs::symlink(s.w.proj(), &link).unwrap();
            let out = verb(&s.w, &link, flag);
            assert_eq!(out.code, 0, "{seam} {flag}: {}", said(&out));
            assert!(!s.container.exists(), "{seam} {flag}");
            assert!(!s.private.exists(), "{seam} {flag}");
        }
    }
    // Moved, with a link where it was.
    let s = Stopped::at(World::new("project-link-left"), "published", true);
    let now = s.w.base.join("elsewhere");
    fs::rename(s.w.proj(), &now).unwrap();
    std::os::unix::fs::symlink(&now, s.w.proj()).unwrap();
    let out = verb(&s.w, &now, "--continue");
    assert_eq!(out.code, 0, "{}", said(&out));
}

/// The record of an older ckpt does not name its store: the repository alone
/// says whose the run is.
#[test]
fn a_record_that_names_no_store_is_judged_by_its_repository() {
    for (flag, copy) in [
        ("--continue", false),
        ("--abandon", false),
        ("--abandon", true),
    ] {
        let s = Stopped::at(World::new("project-no-store"), "published", true);
        let record = s.w.records().pop().unwrap();
        let id = text(&record, &["workspace_id"]).to_string();
        let mut create = get(&record, &["create"]).clone().into_object().unwrap();
        assert!(create.remove("store").is_some());
        let mut record = record.into_object().unwrap();
        record.set("create", JsonValue::Object(create));
        let bytes = checkpoint_format::canonical_bytes(&JsonValue::Object(record)).unwrap();
        let file = s.w.store().join("workspaces").join(format!("{id}.json"));
        fs::write(file, bytes).unwrap();
        if copy {
            let to = s.w.base.join("copy");
            copied(&s.w.proj(), &to);
            lets_go_of_the_record_alone(&s, &to, &[s.w.proj()], "no store");
            s.goes_on("no store");
            continue;
        }
        let out = verb(&s.w, &s.w.proj(), flag);
        assert_eq!(out.code, 0, "{flag}: {}", said(&out));
        assert!(!s.container.exists(), "{flag}");
    }
}

/// Something else is in the place of the private registration: it is not used or
/// removed, and the name comes free.
#[test]
fn a_private_registration_that_is_none_is_let_go_of() {
    for seam in &SEAMS[1..4] {
        for above in [true, false] {
            let at = format!("{seam}, above {above}");
            let s = Stopped::at(World::new("project-private"), seam, true);
            let there = match above {
                true => s.private.parent().unwrap().to_path_buf(),
                false => s.private.clone(),
            };
            if there.exists() {
                fs::remove_dir_all(&there).unwrap();
            }
            fs::write(&there, "mine\n").unwrap();
            let record = s.w.records();
            let out = verb(&s.w, &s.w.proj(), "--abandon");
            let all = said(&out);
            assert_eq!(out.code, 0, "{at}: {all}");
            assert_ne!(s.w.records(), record, "{at}");
            assert!(s.w.records().is_empty(), "{at}: {all}");
            assert!(all.contains(there.to_str().unwrap()), "{at}: {all}");
            assert_eq!(fs::read(&there).unwrap(), b"mine\n", "{at}");
            let list = s.w.git(&s.w.proj(), &["worktree", "list", "--porcelain"]);
            assert!(!list.contains("locked"), "{at}: {list}");
        }
    }
}

/// A run goes on as it began; what it cannot promise any more it does not take.
#[test]
fn a_run_without_sync_is_not_continued_with_it() {
    let s = Stopped::at(World::new("project-sync"), "published", true);
    let record = s.w.records();
    let args = ["ws", "new", "agent", "--continue", "--sync"];
    let out = s.w.ckpt(&args);
    assert_eq!(out.code_word(), "ws/new-sync-not-begun", "{}", said(&out));
    assert_eq!(s.w.records(), record);
    s.goes_on("without it");
}
