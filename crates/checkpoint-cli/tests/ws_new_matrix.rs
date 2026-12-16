//! The `ws new` resume matrix (docs/HAZARDS.md H155): every crash seam, on
//! both paths (the fast store write and the slow checkout git makes through
//! ckpt's private registration), times
//! every owner action in `resume_matrix::ACTIONS`, then the commands an
//! owner runs next: `ws list` and a reclaim dry run (reads), `--continue`,
//! `--abandon` if that refused, `ws release` if a workspace is ready, and
//! every shell command ckpt printed, followed as printed. Each cell keeps
//! the rules R1–R6 in `cli/resume_matrix.rs`, or (a labelled cell: H162,
//! H165, H166) its own asserted outcome. On Windows git makes every checkout,
//! so there is one path; no workspace goes under a `.ckpt-*` folder, so the
//! second location is an ordinary one; and what is printed is followed in
//! PowerShell.
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/ws_new_support.rs"]
mod support;

#[path = "cli/resume_matrix.rs"]
mod matrix;

#[path = "cli/resume_follow.rs"]
mod follow;

use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(windows)]
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use matrix::{code_word, Action, Label, ACTIONS};
use support::{snapshot, text, write, World};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Path_ {
    Fast,
    Slow,
}

fn world(tag: &str, path: Path_) -> World {
    let w = World::new(tag);
    if path == Path_::Slow {
        write(&w.proj(), ".gitattributes", "*.txt eol=crlf\n");
        write(&w.proj(), "lines.txt", "a\nb\n");
        w.git(&w.proj(), &["add", "-A"]);
        w.git(&w.proj(), &["commit", "-q", "-m", "crlf"]);
    }
    w
}

fn records_in(w: &World, state: &str) -> Vec<checkpoint_format::JsonValue> {
    w.records()
        .into_iter()
        .filter(|r| text(r, &["state"]) == state)
        .collect()
}

fn refs(w: &World) -> Vec<String> {
    w.git(
        &w.proj(),
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    )
    .lines()
    .filter(|l| !l.starts_with("refs/heads/agent "))
    .map(str::to_string)
    .collect()
}

fn ckpt(w: &World, args: &[&str], limit: u64) -> (i32, String) {
    follow::bounded(w.ckpt_command(args), Duration::from_secs(limit))
}

/// One cell; `None` when the seam is not on this path or the action does
/// not apply in the state the seam leaves. Otherwise the broken rules.
fn cell(path: Path_, dotted: bool, seam: &str, action: Action) -> Option<Vec<String>> {
    let name = format!(
        "{path:?}{}/{}/{action:?}",
        if dotted { "@.ckpt-mine" } else { "" },
        seam.trim_start_matches("ws-new:")
    );
    let w = world(
        &format!("mx-{}", name.replace(['/', '@', '.'], "-").to_lowercase()),
        path,
    );
    let git = |dir: &Path, args: &[&str]| {
        let out = w.git_out(dir, args);
        (out.code, format!("{}{}", out.stdout, out.stderr))
    };
    let before = refs(&w);
    // The second location: a target whose parent is named like ckpt's own
    // staging (`.ckpt-*`), which nothing may take for a scratch.
    let other = if cfg!(windows) { "other" } else { ".ckpt-mine" };
    let at = w.base.join(other).join("wt");
    std::fs::create_dir_all(at.parent().unwrap()).unwrap();
    let mut args = vec!["ws", "new", "agent"];
    if dotted {
        args.extend(["--path", at.to_str().unwrap()]);
    }
    let out = w.ckpt_crash(seam, &args);
    if !out.stdout.contains(&format!("CRASH-POINT {seam}")) {
        return None;
    }
    let ready_at_crash = records_in(&w, "creating").is_empty();
    let target: PathBuf = match records_in(&w, "creating").first() {
        Some(r) => PathBuf::from(text(r, &["path"])),
        None => w.ws("agent"),
    };
    let common = w.proj().join(".git");
    let staging: Option<PathBuf> = records_in(&w, "creating")
        .first()
        .map(|r| text(r, &["create", "staging"]).to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut owner = matrix::act(
        &git,
        action,
        &w.proj(),
        &target,
        staging.as_deref(),
        "agent",
    )?;
    if action == Action::RmMarker {
        owner.label = Some(Label::H162);
    }
    let mut broken = Vec::new();
    let mut said: Vec<String> = Vec::new();

    // R5: reads change nothing and never hang.
    let registry = w.store().join("workspaces");
    let state = matrix::read_state(&common, &registry);
    for args in [
        &["ws", "list"][..],
        &["ws", "reclaim", "agent", "--dry-run", "--json"][..],
    ] {
        let (code, out) = ckpt(&w, args, 30);
        if code == -9 {
            broken.push(format!("{name}: R5 `ckpt {}` hung", args.join(" ")));
        }
        said.push(out);
    }
    if matrix::read_state(&common, &registry) != state {
        broken.push(format!(
            "{name}: R5 a read changed git's worktree admin or the registry"
        ));
    }

    // GAP R9 (review-scratch): the other verbs an owner or another tool
    // runs at an unfinished workspace refuse it, and a refusal changes
    // nothing; none may delete the tree or the owner's work.
    if !ready_at_crash {
        let t = target.to_string_lossy().into_owned();
        let mut verbs: Vec<Vec<&str>> = vec![
            vec!["ws", "reclaim", "agent", "--yes"],
            vec!["ws", "release", "agent"],
            vec!["ws", "run", "agent", "--", "true"],
            vec!["ws", "new", "agent"],
        ];
        if std::fs::symlink_metadata(&target).is_ok_and(|m| m.is_dir()) {
            verbs.push(vec!["ws", "adopt", t.as_str()]);
        }
        for args in verbs {
            let before = matrix::read_state(&common, &registry);
            let existed = std::fs::symlink_metadata(&target).is_ok();
            let (code, out) = ckpt(&w, &args, 60);
            said.push(out.clone());
            if code == 0 {
                broken.push(format!(
                    "{name}: R9 `ckpt {}` acted on the unfinished workspace: {}",
                    args.join(" "),
                    out.lines().next().unwrap_or("")
                ));
            } else if matrix::read_state(&common, &registry) != before {
                broken.push(format!(
                    "{name}: R9 `ckpt {}` refused ({}) but changed git's worktree admin or the \
                     registry",
                    args.join(" "),
                    code_word(&out)
                ));
            }
            if existed && std::fs::symlink_metadata(&target).is_err() {
                broken.push(format!(
                    "{name}: R9 `ckpt {}` removed the tree",
                    args.join(" ")
                ));
            }
        }
        broken.extend(matrix::owner_kept(
            &git,
            &w.proj(),
            &owner,
            &format!("{name} (R9)"),
        ));
        // A second, unrelated `ws new` while this one is paused: it works,
        // and never takes the paused run's target.
        if !dotted && action == Action::Nothing {
            let (code, out) = ckpt(&w, &["ws", "new", "other"], 120);
            let other = w.ws("other");
            if code != 0 {
                broken.push(format!(
                    "{name}: R9 a second `ws new other` failed while this run is paused: {}",
                    out.lines().next().unwrap_or("")
                ));
            } else if other == target {
                broken.push(format!(
                    "{name}: R9 a second `ws new other` took the paused run's target {}",
                    target.display()
                ));
            }
        }
    }

    // R3: --continue, then --abandon if it refused.
    let (code, out) = ckpt(&w, &["ws", "new", "agent", "--continue"], 120);
    said.push(out.clone());
    let mut finished = code == 0;
    let mut way_out = format!("--continue {code}");
    if code == -9 {
        broken.push(format!("{name}: R5 --continue hung"));
    }
    if action == Action::Nothing && !ready_at_crash && code != 0 {
        broken.push(format!("{name}: an untouched run did not finish: {out}"));
    }
    // R3+: a run still provably the run's, whose owner only added files or
    // touched what ckpt can redo, finishes; a labelled cell has exactly its
    // own outcome (R2.8).
    if !ready_at_crash {
        if let Some(label) = owner.label {
            broken.extend(matrix::check_label(label, "ws/new", code, &out, &name));
        } else if action == Action::ChangeAdminHead && code == 0 {
            // A published registration whose HEAD changed is never finished.
            broken.push(format!(
                "{name}: a registration whose HEAD changed was finished"
            ));
        } else if action != Action::Nothing && matrix::should_finish(action, &owner) && code != 0 {
            broken.push(format!(
                "{name}: R3+ a run the owner left provable did not finish: [{}] {}",
                code_word(&out),
                out.lines().last().unwrap_or("")
            ));
        }
    }
    if code != 0 {
        let (abandon, out2) = ckpt(&w, &["ws", "new", "agent", "--abandon"], 120);
        said.push(out2.clone());
        way_out.push_str(&format!(", --abandon {abandon}"));
        finished = abandon == 0;
        if abandon != 0 && !records_in(&w, "creating").is_empty() {
            broken.push(format!("{name}: R3 no way out: {out}\n---\n{out2}"));
        }
    }
    let _ = finished;

    // The untouched run is exactly git's own checkout.
    if action == Action::Nothing && !ready_at_crash {
        let ws = w.ws("agent");
        let commit = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
        if snapshot(&ws) != w.git_checkout_snapshot(&commit) {
            broken.push(format!("{name}: the finished tree is not git's checkout"));
        }
        if !w.git(&ws, &["status", "--porcelain"]).is_empty() {
            broken.push(format!("{name}: git status is not clean"));
        }
    }

    // R2: a tree that is no longer provably the run's is not finished as
    // its workspace, and ckpt's marker is only where a record names it.
    let ready: Vec<PathBuf> = records_in(&w, "ready")
        .iter()
        .map(|r| PathBuf::from(text(r, &["path"])))
        .collect();
    if !owner.provable && !ready_at_crash && ready.contains(&target) {
        broken.push(format!(
            "{name}: R2 finished on a tree it cannot prove is its own"
        ));
    }
    let named: Vec<PathBuf> = w
        .records()
        .iter()
        .filter(|r| !matches!(text(r, &["state"]), "reclaimed" | "recycled"))
        .map(|r| PathBuf::from(text(r, &["path"])))
        .collect();
    if target.join(".checkpoint-workspace").exists() && !named.contains(&target) {
        broken.push(format!(
            "{name}: R2 ckpt's marker is left in a tree no record names"
        ));
    }

    // GAP R7/R8: a ready workspace is what its record says: git (ref,
    // commit, index) and the files (git's checkout plus the owner's).
    if !ready_at_crash
        && ready.contains(&target)
        && std::fs::symlink_metadata(&target).is_ok_and(|m| m.is_dir())
    {
        let commit = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
        let head_may_move =
            ready_at_crash || owner.commit.is_some() || action == Action::SwitchBranch;
        broken.extend(matrix::git_truth(
            &git,
            &target,
            &owner,
            Some("refs/heads/agent"),
            &commit,
            head_may_move,
            &[],
            &name,
        ));
        if owner.commit.is_none() && !matches!(action, Action::GitInit | Action::HandMade) {
            let mine = matrix::owner_paths(&owner, &target);
            let have: Vec<_> = snapshot(&target)
                .into_iter()
                .filter(|(p, _)| {
                    !mine
                        .iter()
                        .any(|m| m == p || m.starts_with(&format!("{p}/")))
                })
                .collect();
            if have != w.git_checkout_snapshot(&commit) {
                broken.push(format!(
                    "{name}: R8 the ready tree is not git's checkout plus the owner's files"
                ));
            }
        }
    }

    // R4: the next verb that writes removes a ready record's leftover lock;
    // no other ckpt lock is left.
    if ready.contains(&target) {
        let (code, out) = ckpt(&w, &["ws", "release", "agent"], 60);
        said.push(out.clone());
        if code != 0 {
            broken.push(format!("{name}: ws release failed: {out}"));
        }
    }
    let left = matrix::ckpt_locks(&common);
    if !left.is_empty() {
        broken.push(format!("{name}: R4 ckpt locks left: {left:?}"));
    }
    if !records_in(&w, "creating").is_empty() && way_out.ends_with(" 0") {
        broken.push(format!(
            "{name}: R3 a record says creating after a way out succeeded"
        ));
    }

    // GAP: once the way out is taken, the name is free again: a plain
    // `ws new agent` works or refuses, and what it prints is followed (R6).
    let live = w.records().iter().any(|r| {
        text(r, &["name"]) == "agent" && !matches!(text(r, &["state"]), "reclaimed" | "recycled")
    });
    if !live {
        let (code, out) = ckpt(&w, &["ws", "new", "agent"], 120);
        eprintln!(
            "{name}: plain ws new after the way out: {code} [{}]",
            code_word(&out)
        );
        said.push(out);
    }

    // R1: the owner's work, and every ref that was there before.
    broken.extend(matrix::owner_kept(&git, &w.proj(), &owner, &name));
    let after = refs(&w);
    for r in &before {
        if !after.contains(r) {
            broken.push(format!("{name}: R1 ref moved or gone: {r}"));
        }
    }

    // No command that deletes files is told with a hidden folder of `ws new`:
    // what is left in one is what ckpt could not call its own (H197).
    for out in &said {
        for command in follow::printed_commands(out) {
            let deletes = command.starts_with("rm -rf") || command.contains("-Recurse");
            if deletes && command.contains(".ckpt-wsnew-") {
                broken.push(format!(
                    "{name}: offers to delete a hidden folder: {command}"
                ));
            }
        }
    }

    // R6: every printed command, followed as printed.
    broken.extend(follow::follow(
        &git,
        &w.proj(),
        &target,
        &owner,
        &said,
        &name,
    ));
    broken.extend(follow::follow_ckpt(&|a| ckpt(&w, a, 60), &said, &name));
    broken.extend(matrix::owner_kept(
        &git,
        &w.proj(),
        &owner,
        &format!("{name} (R6+)"),
    ));
    eprintln!(
        "{name}: {way_out}{}",
        if broken.is_empty() { "" } else { "  BROKEN" }
    );
    Some(broken)
}

fn run_seam(seam: &str) {
    let mut broken = Vec::new();
    let mut reached = false;
    let mut reached_at: Vec<(Path_, bool)> = Vec::new();
    let all: &[(Path_, bool)] = if cfg!(windows) {
        &[(Path_::Slow, false), (Path_::Slow, true)]
    } else {
        &[
            (Path_::Fast, false),
            (Path_::Slow, false),
            (Path_::Fast, true),
            (Path_::Slow, true),
        ]
    };
    // What the place can matter to; a process costs more on Windows.
    let moves = [Action::Nothing, Action::MoveTree, Action::RmStaging];
    for (path, dotted) in all.iter().copied() {
        for action in ACTIONS {
            if cfg!(windows) && dotted && !moves.contains(action) {
                continue;
            }
            if let Some(b) = cell(path, dotted, seam, *action) {
                reached = true;
                if !reached_at.contains(&(path, dotted)) {
                    reached_at.push((path, dotted));
                }
                broken.extend(b);
            }
        }
    }
    // A location must reach every seam its path reaches: a cell skipped by
    // a setup mistake would otherwise pass in silence.
    for path in [Path_::Fast, Path_::Slow] {
        assert_eq!(
            reached_at.contains(&(path, false)),
            reached_at.contains(&(path, true)),
            "{seam}: {path:?} reached it at one location and not the other"
        );
    }
    assert!(reached, "{seam} was reached on neither path");
    assert!(
        broken.is_empty(),
        "{} broken:\n{}",
        broken.len(),
        broken.join("\n")
    );
}

#[test]
fn matrix_intent_recorded() {
    run_seam("ws-new:intent-recorded");
}
#[test]
fn matrix_staged_private() {
    run_seam("ws-new:staged-private");
}
#[test]
fn matrix_branching_recorded() {
    run_seam("ws-new:branching-recorded");
}
#[test]
fn matrix_branch_made() {
    run_seam("ws-new:branch-made");
}
#[test]
fn matrix_registering_recorded() {
    run_seam("ws-new:registering-recorded");
}
#[test]
fn matrix_published() {
    run_seam("ws-new:published");
}
#[test]
fn matrix_sentinel_written() {
    run_seam("ws-new:sentinel-written");
}
#[test]
fn matrix_placing_recorded() {
    run_seam("ws-new:placing-recorded");
}
#[test]
fn matrix_renamed_unrecorded() {
    run_seam("ws-new:renamed-unrecorded");
}
#[test]
fn matrix_placed_recorded() {
    run_seam("ws-new:placed-recorded");
}
#[test]
fn matrix_staging_cleared() {
    run_seam("ws-new:staging-cleared");
}
#[test]
fn matrix_ready_lock_unremoved() {
    run_seam("ws-new:ready-lock-unremoved");
}

#[test]
fn every_ws_new_seam_is_in_the_matrix() {
    let mut declared: Vec<&str> = checkpoint_store::seam::WS_NEW_CRASH_POINTS.to_vec();
    declared.sort_unstable();
    let mut here = vec![
        "ws-new:intent-recorded",
        "ws-new:staged-private",
        "ws-new:branching-recorded",
        "ws-new:branch-made",
        "ws-new:registering-recorded",
        "ws-new:published",
        "ws-new:sentinel-written",
        "ws-new:placing-recorded",
        "ws-new:renamed-unrecorded",
        "ws-new:placed-recorded",
        "ws-new:staging-cleared",
        "ws-new:ready-lock-unremoved",
    ];
    here.sort_unstable();
    assert_eq!(here, declared);
}

/// A slow checkout killed part way (no seam stands inside git): the run's
/// private staging holds part of a tree and P no index. Nothing was public,
/// so `--continue` builds both again and finishes with git's own checkout.
#[test]
fn a_slow_checkout_killed_part_way_is_built_again() {
    let w = world("gap-slow-checkout", Path_::Slow);
    let out = w.ckpt_crash("ws-new:staged-private", &["ws", "new", "agent"]);
    assert!(out.stdout.contains("CRASH-POINT ws-new:staged-private"));
    let rec = records_in(&w, "creating").pop().expect("creating");
    let target = PathBuf::from(text(&rec, &["path"]));
    let staging = PathBuf::from(text(&rec, &["create", "staging"]));
    let private = PathBuf::from(text(&rec, &["create", "register", "private"]));
    std::fs::remove_file(private.join("index")).unwrap();
    std::fs::remove_file(staging.join("tree").join("lines.txt")).unwrap();
    let (code, said) = ckpt(&w, &["ws", "new", "agent", "--continue"], 120);
    assert_eq!(code, 0, "{said}");
    let commit = text(&rec, &["create", "commit"]).to_string();
    exact_checkout(&w, &target, &commit);
    assert!(!private.exists() && !staging.exists());
}

/// The finished tree is git's own checkout of `commit`, `git status` clean,
/// ckpt's lock gone.
fn exact_checkout(w: &World, target: &Path, commit: &str) {
    assert_eq!(
        snapshot(target),
        w.git_checkout_snapshot(commit),
        "not git's checkout"
    );
    assert_eq!(
        w.git(target, &["status", "--porcelain"]),
        "",
        "git status is not clean"
    );
    let list = w.git(&w.proj(), &["worktree", "list", "--porcelain"]);
    assert!(!list.contains("locked ckpt "), "{list}");
}
