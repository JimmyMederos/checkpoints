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

/// A copy of a project that is a linked worktree has the same repository: only
/// the store tells them apart.
#[test]
fn a_copy_of_a_linked_worktree_leaves_the_first_ones_run_alone() {
    for seam in &SEAMS {
        let first = World::new("project-linked");
        let w = World {
            base: first.base.join("two"),
        };
        fs::create_dir_all(w.base.join("home")).unwrap();
        let proj = w.proj();
        let at = proj.to_str().unwrap();
        first.git(&first.proj(), &["worktree", "add", "-q", "-b", "two", at]);
        let out = w.ckpt(&["init", "--project", "two", "--root", at]);
        assert_eq!(out.code, 0, "{}", said(&out));
        let s = Stopped::at(w, seam, true);
        let copy = s.w.base.join("copy");
        copied(&s.w.proj(), &copy);
        lets_go_of_the_record_alone(&s, &copy, &[first.proj(), s.w.proj()], seam);
        s.goes_on(seam);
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
