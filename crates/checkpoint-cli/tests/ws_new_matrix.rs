//! The `ws new` resume matrix (docs/HAZARDS.md H155): every crash seam, on
//! both paths (the fast store write and the slow `git worktree add`), times
//! every owner action in `resume_matrix::ACTIONS`, then the commands an
//! owner runs next: `ws list` and a reclaim dry run (reads), `--continue`,
//! `--abandon` if that refused, `ws release` if a workspace is ready, and
//! every shell command ckpt printed, followed as printed. Each cell keeps
//! the rules R1–R6 in `cli/resume_matrix.rs`.
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_new_support.rs"]
mod support;

#[path = "cli/resume_matrix.rs"]
mod matrix;

use std::path::{Path, PathBuf};
use std::time::Duration;

use matrix::{Action, ACTIONS};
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
    matrix::bounded(w.ckpt_command(args), Duration::from_secs(limit))
}

fn code_word(said: &str) -> String {
    said.find("[ws/")
        .and_then(|at| {
            said[at + 1..]
                .find(']')
                .map(|end| said[at + 1..at + 1 + end].to_string())
        })
        .unwrap_or_default()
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
    let at = w.base.join(".ckpt-mine").join("wt");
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
    let owner = matrix::act(&git, action, &w.proj(), &target, "agent")?;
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
    // GAP R3+: a run still provably the run's, whose owner only added files
    // or touched what ckpt can redo, finishes.
    if action != Action::Nothing && matrix::should_finish(action) && !ready_at_crash && code != 0 {
        // Reported, not failed: refusing to finish and leaving `--abandon`
        // (which keeps everything) is the chosen trade (H155: when in doubt,
        // let go); R3 still requires the way out.
        let note = format!(
            "{name}: LIVENESS R3+ a run the owner left provable did not finish: [{}] {}",
            code_word(&out),
            out.lines()
                .last()
                .unwrap_or("")
                .chars()
                .take(300)
                .collect::<String>()
        );
        eprintln!("{note}");
    }
    if code != 0 {
        let (abandon, out2) = ckpt(&w, &["ws", "new", "agent", "--abandon"], 120);
        said.push(out2.clone());
        way_out.push_str(&format!(", --abandon {abandon}"));
        finished = abandon == 0;
        if abandon != 0 && !records_in(&w, "creating").is_empty() {
            // The one stop by design: the target is taken by something
            // that is not the run's while its tree waits in staging
            // (H148); the owner moves theirs and runs it again.
            let blocked = code_word(&out2) == "ws/new-placing-blocked"
                && code_word(&out) == "ws/new-placing-blocked";
            if !blocked {
                broken.push(format!("{name}: R3 no way out: {out}\n---\n{out2}"));
            }
        }
    }
    let _ = finished;

    // The untouched run is exactly what `git worktree add` makes.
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

    // R6: every printed command, followed as printed.
    broken.extend(matrix::follow(
        &git,
        &w.proj(),
        &target,
        &owner,
        &said,
        &name,
    ));
    broken.extend(matrix::follow_ckpt(&|a| ckpt(&w, a, 60), &said, &name));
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
    for (path, dotted) in [
        (Path_::Fast, false),
        (Path_::Slow, false),
        (Path_::Fast, true),
        (Path_::Slow, true),
    ] {
        for action in ACTIONS {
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
fn matrix_staged_unplaced() {
    run_seam("ws-new:staged-unplaced");
}
#[test]
fn matrix_placing_recorded() {
    run_seam("ws-new:placing-recorded");
}
#[test]
fn matrix_placed_git_unattached() {
    run_seam("ws-new:placed-git-unattached");
}
#[test]
fn matrix_git_added_unmarked() {
    run_seam("ws-new:git-added-unmarked");
}
#[test]
fn matrix_git_moved_unrepaired() {
    run_seam("ws-new:git-moved-unrepaired");
}
#[test]
fn matrix_git_indexed_unmoved() {
    run_seam("ws-new:git-indexed-unmoved");
}
#[test]
fn matrix_index_written_unlinked() {
    run_seam("ws-new:index-written-unlinked");
}
#[test]
fn matrix_excluded_unmarked() {
    run_seam("ws-new:excluded-unmarked");
}
#[test]
fn matrix_marked_unplaced() {
    run_seam("ws-new:marked-unplaced");
}
#[test]
fn matrix_placed_unrepaired() {
    run_seam("ws-new:placed-unrepaired");
}
#[test]
fn matrix_attached_record_unfinished() {
    run_seam("ws-new:attached-record-unfinished");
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
        "ws-new:staged-unplaced",
        "ws-new:placing-recorded",
        "ws-new:placed-git-unattached",
        "ws-new:git-added-unmarked",
        "ws-new:git-moved-unrepaired",
        "ws-new:git-indexed-unmoved",
        "ws-new:index-written-unlinked",
        "ws-new:excluded-unmarked",
        "ws-new:marked-unplaced",
        "ws-new:placed-unrepaired",
        "ws-new:attached-record-unfinished",
        "ws-new:ready-lock-unremoved",
    ];
    here.sort_unstable();
    assert_eq!(here, declared);
}

/// GAP (review-scratch): a slow-path `git worktree add` killed after it wrote
/// its admin files (HEAD, the branch, ckpt's lock: git writes `locked` with
/// the reason first) and before its checkout. No seam can stand inside git;
/// this builds that state by hand with `--no-checkout`, then runs what an
/// owner runs. H155 says a registration that carries the run's lock is the
/// run's and `--continue` finishes it.
#[test]
fn gap_slow_add_killed_before_checkout() {
    let w = world("gap-slow-add", Path_::Slow);
    let out = w.ckpt_crash("ws-new:intent-recorded", &["ws", "new", "agent"]);
    assert!(out.stdout.contains("CRASH-POINT ws-new:intent-recorded"));
    let rec = records_in(&w, "creating").pop().expect("creating");
    let target = PathBuf::from(text(&rec, &["path"]));
    let nonce = text(&rec, &["create", "marker_nonce"]).to_string();
    let commit = text(&rec, &["create", "commit"]).to_string();
    // Where the slow path's add checks out: the run's own scratch (the tree
    // is renamed to the target once whole).
    let at = PathBuf::from(text(&rec, &["create", "git_temp"])).join(target.file_name().unwrap());
    std::fs::create_dir_all(at.parent().unwrap()).unwrap();
    w.git(
        &w.proj(),
        &[
            "worktree",
            "add",
            "-q",
            "--no-checkout",
            "--lock",
            "--reason",
            &format!("ckpt {nonce}"),
            "-b",
            "agent",
            at.to_str().unwrap(),
            &commit,
        ],
    );
    let (code, said) = ckpt(&w, &["ws", "new", "agent", "--continue"], 120);
    eprintln!("--continue {code}: {said}");
    if code == 0 {
        exact_checkout(&w, &target, &commit);
    }
    let (acode, asaid) = ckpt(&w, &["ws", "new", "agent", "--abandon"], 120);
    eprintln!("--abandon {acode}: {asaid}");
    let (ncode, nsaid) = ckpt(&w, &["ws", "new", "agent"], 120);
    eprintln!("ws new again {ncode}: {nsaid}");
    assert_eq!(
        code, 0,
        "a registration carrying the run's lock, at the planned ref and commit, with nothing \
         but git's own (unfinished) work in it, is not finished by --continue"
    );
}

/// GAP (review-scratch): the same kill after git's checkout wrote the
/// files and before it wrote the index (the index is written last).
#[test]
fn gap_slow_add_killed_before_its_index() {
    let w = world("gap-slow-index", Path_::Slow);
    let out = w.ckpt_crash("ws-new:git-added-unmarked", &["ws", "new", "agent"]);
    assert!(out.stdout.contains("CRASH-POINT ws-new:git-added-unmarked"));
    let target = PathBuf::from(text(&records_in(&w, "creating").pop().unwrap(), &["path"]));
    let admin = w
        .proj()
        .join(".git/worktrees")
        .join(target.file_name().unwrap());
    std::fs::remove_file(admin.join("index")).unwrap();
    let (code, said) = ckpt(&w, &["ws", "new", "agent", "--continue"], 120);
    eprintln!("--continue {code}: {said}");
    assert_eq!(
        code, 0,
        "a checkout whose index git had not written yet is not finished"
    );
    let commit = w.git(&w.proj(), &["rev-parse", "HEAD"]).trim().to_string();
    exact_checkout(&w, &target, &commit);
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
