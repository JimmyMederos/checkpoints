//! The implementation review of the atomic registration (`ws new`): each
//! test is a reviewer's reproduction or source scenario, ported (findings
//! 1, 3, 4, 5 and the audit's layout item; docs/HAZARDS.md H148, H155,
//! H164, H167).
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/ws_new_support.rs"]
mod support;

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use support::{text, write, World};

fn said(out: &support::Out) -> String {
    format!("{}{}", out.stdout, out.stderr)
}

fn root_reads_anything() -> bool {
    cfg!(unix)
        && std::process::Command::new("id")
            .arg("-u")
            .output()
            .is_ok_and(|o| o.stdout == b"0\n")
}

fn creating(w: &World) -> checkpoint_format::JsonValue {
    w.records()
        .into_iter()
        .find(|r| text(r, &["state"]) == "creating")
        .expect("a creating record")
}

fn kill(w: &World, seam: &str, extra: &[&str]) {
    let mut args = vec!["ws", "new", "agent"];
    args.extend_from_slice(extra);
    let out = w.ckpt_crash(seam, &args);
    assert!(
        out.stdout.contains(&format!("CRASH-POINT {seam}")),
        "{}",
        said(&out)
    );
}

/// The admin directory carrying the run's lock.
fn locked_admin(w: &World) -> PathBuf {
    let dir = w.proj().join(".git/worktrees");
    fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| fs::read_to_string(p.join("locked")).is_ok_and(|t| t.starts_with("ckpt ")))
        .expect("a registration with ckpt's lock")
}

/// Finding 5 (reproduced twice by the reviewer): `extensions.worktreeConfig
/// = yes` is on for git; the invoking worktree's `config.worktree` is copied
/// to the new registration as with canonical `true`.
#[test]
fn a_worktree_config_extension_spelled_yes_is_on() {
    let w = World::new("wtconfig-yes");
    let proj = w.proj();
    w.git(&proj, &["config", "extensions.worktreeConfig", "yes"]);
    w.git(
        &proj,
        &["config", "--worktree", "user.name", "source-worktree"],
    );
    w.git(&proj, &["config", "--worktree", "core.autocrlf", "true"]);
    let doc = w.new_ws(&["agent"]);
    let ws = PathBuf::from(text(&doc, &["workspace", "path"]));
    let admin = PathBuf::from(
        fs::read_to_string(ws.join(".git"))
            .unwrap()
            .trim()
            .trim_start_matches("gitdir: "),
    );
    assert!(admin.join("config.worktree").is_file(), "copied");
    assert_eq!(
        w.git(&ws, &["config", "--worktree", "--get", "user.name"])
            .trim(),
        "source-worktree"
    );
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
}

/// Finding 4 (reproduced twice): a `gitdir:` include reachable only through
/// an `onbranch:` include that the new branch activates in the private
/// registration is refused like a direct one, before anything is written.
#[test]
fn a_gitdir_include_behind_an_onbranch_include_is_refused() {
    let w = World::new("nested-include");
    let crlf = w.base.join("crlf.inc");
    let outer = w.base.join("outer.inc");
    fs::write(&crlf, "[core]\n\tautocrlf = true\n").unwrap();
    fs::write(
        &outer,
        format!(
            "[includeIf \"gitdir:**/ckpt-staging/**\"]\n\tpath = {}\n",
            crlf.display().to_string().replace('\\', "/")
        ),
    )
    .unwrap();
    w.git(
        &w.proj(),
        &[
            "config",
            "includeIf.onbranch:agent.path",
            outer.to_str().unwrap(),
        ],
    );
    let out = w.ckpt(&["ws", "new", "agent"]);
    assert_eq!(out.code, 1, "{}", said(&out));
    assert_eq!(out.code_word(), "ws/new-conditional-config");
    assert!(w.records().is_empty());
    assert!(w.ws_root_names().is_empty(), "{:?}", w.ws_root_names());
}

/// Audit item (R2.5): sparse checkout is refused at plan time, never taken
/// to the git method.
#[test]
fn sparse_checkout_is_refused_not_routed_to_git() {
    let w = World::new("sparse");
    w.git(&w.proj(), &["config", "core.sparseCheckout", "true"]);
    let out = w.ckpt(&["ws", "new", "agent"]);
    assert_eq!(out.code, 1, "{}", said(&out));
    assert_eq!(out.code_word(), "ws/new-unsupported-repository");
    assert!(w.records().is_empty());
}

/// Finding 1: a published registration whose HEAD changed (the lock kept)
/// is not adopted and placed into ready.
#[test]
fn a_published_registration_whose_head_changed_is_not_finished() {
    let w = World::new("admin-head");
    kill(&w, "ws-new:published", &[]);
    let admin = locked_admin(&w);
    let commit = w.git(&w.proj(), &["rev-parse", "HEAD~1"]);
    fs::write(admin.join("HEAD"), commit).unwrap();
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    assert_eq!(out.code, 1, "{}", said(&out));
    assert_eq!(out.code_word(), "ws/new-not-ours", "{}", said(&out));
    assert!(!w.ws("agent").exists(), "nothing was placed");
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    assert!(
        admin.join("HEAD").is_file(),
        "the changed registration is kept"
    );
}

/// Finding 1 (R3.1): a placed tree moved back into its staging, its `.git`
/// changed: it is validated before it is placed again, without rewriting
/// anything, and not finished.
#[test]
fn a_moved_back_tree_whose_gitfile_changed_is_not_placed_or_rewritten() {
    let w = World::new("moved-back-gitfile");
    kill(&w, "ws-new:placed-recorded", &[]);
    let staging = PathBuf::from(text(&creating(&w), &["create", "staging"]));
    let ws = w.ws("agent");
    fs::rename(&ws, staging.join("tree")).unwrap();
    let gitfile = staging.join("tree/.git");
    fs::write(&gitfile, "gitdir: /somewhere/else\n").unwrap();
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    assert_eq!(out.code, 1, "{}", said(&out));
    assert_eq!(out.code_word(), "ws/new-not-ours", "{}", said(&out));
    assert!(!ws.exists(), "not placed");
    assert_eq!(
        fs::read_to_string(&gitfile).unwrap(),
        "gitdir: /somewhere/else\n",
        "never rewritten"
    );
}

/// Finding 1 (R3.3): a placed, detached slow run (whose resume reads no
/// commit to plan) whose commit git cannot read is not made ready on its
/// raw HEAD.
#[test]
fn a_placed_run_whose_commit_cannot_be_read_stops() {
    if root_reads_anything() {
        return;
    }
    let w = World::new("commit-unreadable");
    write(&w.proj(), ".gitattributes", "*.txt eol=crlf\n");
    write(&w.proj(), "lines.txt", "a\nb\n");
    w.git(&w.proj(), &["add", "-A"]);
    w.git(&w.proj(), &["commit", "-q", "-m", "crlf"]);
    kill(&w, "ws-new:placed-recorded", &["--detach"]);
    let commit = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
    let object = w
        .proj()
        .join(".git/objects")
        .join(&commit[..2])
        .join(&commit[2..]);
    assert!(object.is_file(), "a loose commit object");
    let held = support::Unreadable::new(&object);
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    drop(held);
    assert_eq!(out.code, 1, "{}", said(&out));
    assert_eq!(out.code_word(), "ws/new-git-unanswered", "{}", said(&out));
    assert_eq!(text(&creating(&w), &["state"]), "creating");
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    assert_eq!(out.code, 0, "{}", said(&out));
}

/// Finding 3: a tree that was public, moved back into its staging (made
/// again after cleanup) with the target taken, is kept by `--abandon` and
/// its staging keeps the sentinel: a later `ws new` there never offers to
/// remove it.
#[test]
fn a_kept_public_tree_in_staging_is_never_offered_for_removal() {
    let w = World::new("kept-public");
    kill(&w, "ws-new:staging-cleared", &[]);
    let staging = PathBuf::from(text(&creating(&w), &["create", "staging"]));
    assert!(!staging.exists(), "cleanup removed S");
    let ws = w.ws("agent");
    fs::create_dir(&staging).unwrap();
    write(&ws, "owner.txt", "the owner's\n");
    fs::rename(&ws, staging.join("tree")).unwrap();
    fs::create_dir(&ws).unwrap();
    write(&ws, "other.txt", "something else\n");
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    assert_eq!(out.code, 0, "{}", said(&out));
    assert!(w.records().is_empty());
    // On Windows a folder that the owner made is not private, so ckpt writes
    // nothing in it, and no later command offers to remove it either.
    assert_eq!(
        staging.join("placing").is_file(),
        !cfg!(windows),
        "the history stays in S"
    );
    assert!(staging.join("tree/owner.txt").is_file());
    let path = ws.with_file_name("again");
    let out = w.ckpt(&["ws", "new", "again", "--path", path.to_str().unwrap()]);
    let text = said(&out);
    assert!(
        !text.contains(&format!("rm -rf -- '{}'", staging.display()))
            && !text.contains("Remove-Item"),
        "{text}"
    );
    assert!(staging.join("tree/owner.txt").is_file());
}

/// The staging of a run that no record names, and one that `--abandon` left
/// because somebody's files are in it, are named, and no command that deletes
/// them is printed, whatever is in them and whoever can use them (H197).
#[test]
fn no_staging_directory_is_ever_offered_for_removal() {
    for what in [
        "as it was",
        "a file beside the tree",
        "let go of with somebody's file in it",
        "opened to others",
        "its tree unreadable",
        "unreadable",
    ] {
        // Windows: what others can use there is W54's, `ws_new_windows.rs`.
        if cfg!(windows) && (what.ends_with("unreadable") || what == "opened to others") {
            continue;
        }
        if what.ends_with("unreadable") && root_reads_anything() {
            eprintln!("SKIP: root reads every folder: {what}");
            continue;
        }
        let w = World::new("never-offered");
        kill(&w, "ws-new:staged-private", &[]);
        let record = creating(&w);
        let staging = PathBuf::from(text(&record, &["create", "staging"]));
        let mut all = Vec::new();
        if what.starts_with("let go of") {
            write(&staging, "tree/mine.txt", "the owner's\n");
            let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
            assert_eq!(out.code, 0, "{what}: {}", said(&out));
            all.push(out);
        } else {
            let id = text(&record, &["workspace_id"]);
            fs::remove_file(w.store().join("workspaces").join(format!("{id}.json"))).unwrap();
        }
        #[cfg(unix)]
        let mode = |at: &PathBuf, mode| {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(at, fs::Permissions::from_mode(mode)).unwrap();
        };
        match what {
            "a file beside the tree" => write(&staging, "mine.txt", "the owner's\n"),
            #[cfg(unix)]
            "opened to others" => mode(&staging, 0o755),
            #[cfg(unix)]
            "its tree unreadable" => mode(&staging.join("tree"), 0o000),
            #[cfg(unix)]
            "unreadable" => mode(&staging, 0o000),
            _ => {}
        }
        for args in [
            &["ws", "new", "again", "--dry-run", "--json"][..],
            &["ws", "new", "again", "--json"],
            &["ws", "new", "once-more"],
        ] {
            all.push(w.ckpt(args));
        }
        #[cfg(unix)]
        {
            mode(&staging, 0o700);
            mode(&staging.join("tree"), 0o755);
        }
        let name = staging.file_name().unwrap().to_str().unwrap();
        for out in &all {
            let case = format!("{what}: {}", said(out));
            assert_eq!(out.code, 0, "{case}");
            assert!(said(out).contains(name), "{case}");
            for deletes in ["rm -", "rmdir", "Remove-Item", "Delete("] {
                assert!(!said(out).contains(deletes), "{case}");
            }
        }
        assert!(staging.join("tree/README.md").is_file(), "{what}");
    }
}

/// How the commit goes unanswered on `--continue`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unanswered {
    /// The loose object unreadable: the resume's own in-process read of the
    /// commit's tree refuses first (`ws/new-resume-unreadable`).
    Unreadable,
    /// git's `cat-file --batch-check` runs for real, then is killed before
    /// it answers: the in-process read succeeds, and the decision's own
    /// commit question is the one left unanswered (`ws/new-git-unanswered`).
    Killed,
}

/// The third implementation check's gap 2, end to end: a run stopped
/// before it published (at branching, the branch not made; and with the
/// branch made, not yet published) whose planned commit goes unanswered
/// stops on `--continue` before it makes the branch, publishes a
/// registration or places a tree, with the record unchanged; once git
/// answers it finishes.
#[test]
fn a_run_before_publication_whose_commit_is_unanswered_publishes_nothing() {
    if root_reads_anything() {
        return;
    }
    for seam in ["ws-new:branching-recorded", "ws-new:branch-made"] {
        for how in [Unanswered::Unreadable, Unanswered::Killed] {
            if cfg!(windows) && how == Unanswered::Killed {
                // A script cannot stand for `git.exe`.
                eprintln!("NOT-ON-WINDOWS {seam}, {how:?}: no wrapper for git");
                continue;
            }
            let w = World::new("commit-unanswered-early");
            write(&w.proj(), "fresh.txt", "a loose commit\n");
            w.git(&w.proj(), &["add", "-A"]);
            w.git(&w.proj(), &["commit", "-q", "-m", "fresh"]);
            kill(&w, seam, &[]);
            let before = creating(&w);
            let branch = w.git(&w.proj(), &["branch", "--list", "agent"]);
            let admins = || {
                fs::read_dir(w.proj().join(".git/worktrees"))
                    .map(|d| d.flatten().count())
                    .unwrap_or(0)
            };
            let admins_before = admins();
            let out = match how {
                Unanswered::Unreadable => {
                    let commit = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
                    let object = w
                        .proj()
                        .join(".git/objects")
                        .join(&commit[..2])
                        .join(&commit[2..]);
                    assert!(object.is_file(), "{seam}: a loose commit object");
                    let held = support::Unreadable::new(&object);
                    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
                    drop(held);
                    // Git made this checkout on Windows, so git is asked.
                    let code = if cfg!(windows) {
                        "ws/new-git-unanswered"
                    } else {
                        "ws/new-resume-unreadable"
                    };
                    assert_eq!(out.code_word(), code, "{seam}: {}", said(&out));
                    out
                }
                Unanswered::Killed => {
                    let (path, log) = killed_git(&w, "cat-file --batch-check=%(objecttype)");
                    let out = w.ckpt_env(&[("PATH", path)], &["ws", "new", "agent", "--continue"]);
                    assert!(
                        fs::read_to_string(&log).is_ok_and(|t| !t.is_empty()),
                        "{seam}: the real query ran"
                    );
                    assert_eq!(
                        out.code_word(),
                        "ws/new-git-unanswered",
                        "{seam}: {}",
                        said(&out)
                    );
                    out
                }
            };
            let at = format!("{seam}, {how:?}");
            assert_eq!(out.code, 1, "{at}: {}", said(&out));
            assert_eq!(creating(&w), before, "{at}: the record is unchanged");
            assert_eq!(
                w.git(&w.proj(), &["branch", "--list", "agent"]),
                branch,
                "{at}: the branch is as it was"
            );
            assert_eq!(admins(), admins_before, "{at}: nothing published");
            let target = text(&before, &["path"]).to_string();
            assert!(
                fs::symlink_metadata(&target).is_err(),
                "{at}: nothing placed"
            );
            let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
            assert_eq!(out.code, 0, "{at}: {}", said(&out));
        }
    }
}

/// A `git` first on PATH that runs the real command whose arguments
/// contain `args`, logging its output, then is killed before it answers;
/// every other command is the real git. Returns PATH and the log.
fn killed_git(w: &World, args: &str) -> (String, PathBuf) {
    let bin = w.proj().parent().unwrap().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let real = String::from_utf8(
        std::process::Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let log = bin.join("answered.log");
    let script = bin.join("git");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\ncase \" $* \" in *\" {args} \"*) \"{real}\" \"$@\" >> \"{log}\" 2>&1; \
             kill -9 $$ ;; *) exec \"{real}\" \"$@\" ;; esac\n",
            real = real.trim(),
            log = log.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    (path, log)
}
