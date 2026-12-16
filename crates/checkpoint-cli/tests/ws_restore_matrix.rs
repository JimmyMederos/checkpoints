//! The `ws restore` resume matrix (docs/HAZARDS.md H155): every crash seam,
//! for a plain tree, a linked git worktree, and a linked worktree restored
//! `--to` a path under a `.ckpt-*` parent, times every owner action in
//! `resume_matrix::ACTIONS`, then what an owner runs next: `ws list` (a
//! read), the restore again, `--abandon` if that refused, `ws release` if
//! the workspace is ready, and every shell command ckpt printed, followed as
//! printed. Each cell keeps the rules R1–R6 in `cli/resume_matrix.rs`, or
//! (a labelled cell: H162, H165) its own asserted outcome. On Windows no
//! workspace goes under a `.ckpt-*` folder: the third kind is restored `--to`
//! an ordinary one there, and what is printed is followed in PowerShell.
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

#[path = "cli/ws_restore_support.rs"]
mod support;

#[path = "cli/resume_matrix.rs"]
mod matrix;

#[path = "cli/resume_follow.rs"]
mod follow;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use matrix::{Action, Label, ACTIONS};
use support::{ckpt_command, record_state};
use ws_sandbox::{git, repo, with_origin, Sandbox};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Plain,
    Git,
    GitDotted,
}

struct World {
    sb: Sandbox,
    name: &'static str,
    id: String,
    target: PathBuf,
    common: Option<PathBuf>,
    to: Option<PathBuf>,
    /// GAP: the tree's files before the reclaim (what the restore must
    /// bring back), and `git status` paths then (a git tree).
    expected: Vec<(String, support::Entry)>,
    baseline: Vec<String>,
}

fn world(tag: &str, kind: Kind) -> World {
    let sb = Sandbox::new(tag);
    if kind == Kind::Plain {
        let tree = sb.tree("alpha");
        let expected = support::project_snapshot(&tree, &["target"]);
        let id = sb.adopt(&tree);
        let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        return World {
            sb,
            name: "alpha",
            id,
            target: tree,
            common: None,
            to: None,
            expected,
            baseline: Vec::new(),
        };
    }
    let main = repo(&sb, "main");
    with_origin(&sb, &main, "main");
    let tree = sb.ws_dir().join("wt1");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            tree.to_str().unwrap(),
        ],
    );
    git(&tree, &["push", "-q", "origin", "feature"]);
    ws_sandbox::dirty(&tree);
    let expected = support::project_snapshot(&tree, &["target"]);
    let baseline = matrix::status_paths(&git_run, &tree);
    let id = sb.adopt(&tree);
    let out = sb.ckpt(&["ws", "reclaim", "wt1", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let (target, to) = if kind == Kind::GitDotted {
        let other = if cfg!(windows) { "other" } else { ".ckpt-mine" };
        let to = sb.0.join(other).join("wt1");
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        (to.clone(), Some(to))
    } else {
        (tree, None)
    };
    World {
        sb,
        name: "wt1",
        id,
        target,
        common: Some(main.join(".git")),
        to,
        expected,
        baseline,
    }
}

fn git_run(dir: &Path, args: &[&str]) -> (i32, String) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .expect("spawn git");
    (
        out.status.code().unwrap_or(-1),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

fn ckpt(w: &World, args: &[&str], limit: u64) -> (i32, String) {
    follow::bounded(ckpt_command(&w.sb, args), Duration::from_secs(limit))
}

fn restore_args<'a>(w: &'a World, extra: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec!["ws", "restore", w.name];
    if let Some(to) = &w.to {
        args.extend(["--to", to.to_str().unwrap()]);
    }
    args.extend_from_slice(extra);
    args
}

fn cell(kind: Kind, seam: &str, action: Action) -> Option<Vec<String>> {
    let name = format!(
        "{kind:?}/{}/{action:?}",
        seam.trim_start_matches("ws-restore:")
    );
    let w = world(
        &format!("rmx-{}", name.replace('/', "-").to_lowercase()),
        kind,
    );
    let refs_of = |w: &World| -> Vec<String> {
        match &w.common {
            Some(c) => git_run(
                c.parent().unwrap(),
                &["for-each-ref", "--format=%(refname) %(objectname)"],
            )
            .1
            .lines()
            .map(str::to_string)
            .collect(),
            None => Vec::new(),
        }
    };
    let refs_before = refs_of(&w);
    let feature_head = w
        .common
        .as_ref()
        .map(|c| {
            git_run(c.parent().unwrap(), &["rev-parse", "feature"])
                .1
                .trim()
                .to_string()
        })
        .unwrap_or_default();
    let out = w.sb.ckpt_crash(seam, &restore_args(&w, &["--yes"]));
    if !out.stdout.contains(&format!("CRASH-POINT {seam}")) {
        return None;
    }
    let ready_at_crash = record_state(&w.sb, &w.id) != "restoring";
    // The project the owner's git commands run from: the main repository,
    // or (a plain tree) the project directory.
    let proj = w
        .common
        .as_ref()
        .map(|c| c.parent().unwrap().to_path_buf())
        .unwrap_or(w.sb.project());
    if w.common.is_none() && matches!(action, Action::Prune | Action::HandMade) {
        return None;
    }
    // A restore makes no branch: a ref lock (H166) has nothing to stand in.
    if action == Action::RefLock {
        return None;
    }
    let staging: Option<PathBuf> = (record_state(&w.sb, &w.id) == "restoring")
        .then(|| {
            let rec = w.sb.record(&w.id);
            ws_sandbox::get(&rec, &["restore", "staging"])
                .as_array()
                .and_then(|a| a.last())
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
        })
        .flatten();
    let mut owner = matrix::act(
        &git_run,
        action,
        &proj,
        &w.target,
        staging.as_deref(),
        "owner-branch",
    )?;
    if action == Action::RmMarker {
        owner.label = Some(Label::H162);
    }
    let mut broken = Vec::new();
    let mut said: Vec<String> = Vec::new();
    let common = w.common.clone().unwrap_or_else(|| w.sb.0.join("no-git"));

    // R5: a read changes nothing and never hangs.
    let registry = w.sb.store().join("workspaces");
    let state = matrix::read_state(&common, &registry);
    let (code, out) = ckpt(&w, &["ws", "list"], 30);
    if code == -9 {
        broken.push(format!("{name}: R5 `ckpt ws list` hung"));
    }
    said.push(out);
    if matrix::read_state(&common, &registry) != state {
        broken.push(format!(
            "{name}: R5 ws list changed git's worktree admin or the registry"
        ));
    }

    // GAP R9 (review-scratch): other verbs at a workspace being restored
    // refuse it, a refusal changes nothing, and none removes the tree.
    if !ready_at_crash {
        let t = w.target.to_string_lossy().into_owned();
        let elsewhere = w.sb.0.join("elsewhere").join(w.name);
        std::fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        let e = elsewhere.to_string_lossy().into_owned();
        let mut verbs: Vec<Vec<&str>> = vec![
            vec!["ws", "reclaim", w.name, "--yes"],
            vec!["ws", "release", w.name],
        ];
        if cfg!(target_os = "linux") {
            verbs.push(vec!["ws", "run", w.name, "--", "true"]);
        }
        // (`ws restore <name> --to <elsewhere> --yes` re-targets an
        // unplaced restore by design; it is left out so it does not
        // change what the cell checks.)
        let _ = &e;
        if std::fs::symlink_metadata(&w.target).is_ok_and(|m| m.is_dir()) {
            verbs.push(vec!["ws", "adopt", t.as_str()]);
        }
        for args in verbs {
            let before = matrix::read_state(&common, &registry);
            let existed = std::fs::symlink_metadata(&w.target).is_ok();
            let (code, out) = ckpt(&w, &args, 60);
            said.push(out.clone());
            if code == 0 {
                broken.push(format!(
                    "{name}: R9 `ckpt {}` acted on the workspace being restored: {}",
                    args.join(" "),
                    out.lines().next().unwrap_or("")
                ));
            } else if matrix::read_state(&common, &registry) != before {
                broken.push(format!(
                    "{name}: R9 `ckpt {}` refused but changed git's worktree admin or the registry",
                    args.join(" ")
                ));
            }
            if existed && std::fs::symlink_metadata(&w.target).is_err() {
                broken.push(format!(
                    "{name}: R9 `ckpt {}` removed the tree",
                    args.join(" ")
                ));
            }
        }
        broken.extend(matrix::owner_kept(
            &git_run,
            &proj,
            &owner,
            &format!("{name} (R9)"),
        ));
    }

    // R3: the restore again, then --abandon if it refused.
    let (code, out) = ckpt(&w, &restore_args(&w, &["--yes"]), 120);
    said.push(out.clone());
    let mut way_out = format!("rerun {code}");
    if code == -9 {
        broken.push(format!("{name}: R5 the rerun hung"));
    }
    if action == Action::Nothing && !ready_at_crash && code != 0 {
        broken.push(format!(
            "{name}: an untouched restore did not finish: {out}"
        ));
    }
    // R3+: a restore still provably the run's finishes; a labelled cell has
    // exactly its own outcome (R2.8).
    if !ready_at_crash {
        if let Some(label) = owner.label {
            broken.extend(matrix::check_label(label, "ws/restore", code, &out, &name));
        } else if action == Action::ChangeAdminHead && code == 0 {
            // A published registration whose HEAD changed is never finished.
            broken.push(format!(
                "{name}: a registration whose HEAD changed was finished"
            ));
        } else if action != Action::Nothing && matrix::should_finish(action, &owner) && code != 0 {
            broken.push(format!(
                "{name}: R3+ a restore the owner left provable did not finish: [{}] {}",
                matrix::code_word(&out),
                out.lines().last().unwrap_or("")
            ));
        }
    }
    if code != 0 && record_state(&w.sb, &w.id) == "restoring" {
        let (abandon, out2) = ckpt(&w, &["ws", "restore", w.name, "--abandon"], 120);
        said.push(out2.clone());
        way_out.push_str(&format!(", --abandon {abandon}"));
        if record_state(&w.sb, &w.id) == "restoring" {
            broken.push(format!("{name}: R3 no way out: {out}\n---\n{out2}"));
        }
    }

    // GAP R2/R7/R8: what the ready record says is what is there.
    if record_state(&w.sb, &w.id) == "ready" {
        let rec = w.sb.record(&w.id);
        let attached = rec
            .as_object()
            .and_then(|o| o.get("restore"))
            .and_then(|r| r.as_object())
            .and_then(|r| r.get("git"))
            .and_then(|g| g.as_str())
            == Some("attached");
        let named = ws_sandbox::text(&rec, &["path"]).to_string();
        if attached && !owner.provable && !ready_at_crash && Path::new(&named) == w.target.as_path()
        {
            broken.push(format!(
                "{name}: R2 recorded `attached` around a tree it cannot prove is its own"
            ));
        }
        let at_target = std::fs::symlink_metadata(&w.target).is_ok_and(|m| m.is_dir())
            && std::path::Path::new(&named) == w.target.as_path();
        if attached && at_target && !ready_at_crash {
            let head_may_move =
                ready_at_crash || owner.commit.is_some() || action == Action::SwitchBranch;
            broken.extend(matrix::git_truth(
                &git_run,
                &w.target,
                &owner,
                Some("refs/heads/feature"),
                &feature_head,
                head_may_move,
                &w.baseline,
                &name,
            ));
        }
        if at_target && !matches!(action, Action::HandMade) {
            let mine = matrix::owner_paths(&owner, &w.target);
            let have: Vec<_> = support::project_snapshot(&w.target, &["target"])
                .into_iter()
                .filter(|(p, _)| !mine.iter().any(|m| m == p))
                .collect();
            if have != w.expected {
                broken.push(format!(
                    "{name}: R8 the restored tree is not what was reclaimed (plus the owner's files)"
                ));
            }
        }
    }

    // R4: the next verb that writes removes a ready record's leftover lock.
    if record_state(&w.sb, &w.id) == "ready" {
        let (code, out) = ckpt(&w, &["ws", "release", w.name], 60);
        said.push(out.clone());
        if code != 0 {
            broken.push(format!("{name}: ws release failed: {out}"));
        }
    }
    if w.common.is_some() {
        let left = matrix::ckpt_locks(&common);
        if !left.is_empty() {
            broken.push(format!("{name}: R4 ckpt locks left: {left:?}"));
        }
    }

    // R1 and R6.
    broken.extend(matrix::owner_kept(&git_run, &proj, &owner, &name));
    // GAP R1: no branch ckpt did not make is moved or deleted.
    let refs_after = refs_of(&w);
    for r in &refs_before {
        let name_of = r.split(' ').next().unwrap_or("");
        let moved_by_owner = owner
            .commit
            .as_ref()
            .is_some_and(|c| refs_after.contains(&format!("{name_of} {c}")));
        if !refs_after.contains(r) && !moved_by_owner {
            broken.push(format!("{name}: R1 ref moved or gone: {r}"));
        }
    }
    broken.extend(follow::follow(
        &git_run, &proj, &w.target, &owner, &said, &name,
    ));
    broken.extend(follow::follow_ckpt(&|a| ckpt(&w, a, 60), &said, &name));
    broken.extend(matrix::owner_kept(
        &git_run,
        &proj,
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
    let mut kinds: Vec<Kind> = Vec::new();
    for kind in [Kind::Plain, Kind::Git, Kind::GitDotted] {
        for action in ACTIONS {
            // On Windows the third kind differs in its path alone: the
            // actions that move or remove what stands there are enough.
            let moves = [
                Action::Nothing,
                Action::DeleteTree,
                Action::MoveTree,
                Action::RmStaging,
                Action::MoveBackIntoStaging,
            ];
            if cfg!(windows) && kind == Kind::GitDotted && !moves.contains(action) {
                continue;
            }
            if let Some(b) = cell(kind, seam, *action) {
                reached = true;
                if !kinds.contains(&kind) {
                    kinds.push(kind);
                }
                broken.extend(b);
            }
        }
    }
    // Both git locations reach the same seams: a setup mistake must not
    // skip cells in silence.
    assert_eq!(
        kinds.contains(&Kind::Git),
        kinds.contains(&Kind::GitDotted),
        "{seam}: reached at one git location and not the other"
    );
    assert!(reached, "{seam} was reached by no kind of tree");
    assert!(
        broken.is_empty(),
        "{} broken:\n{}",
        broken.len(),
        broken.join("\n")
    );
}

#[test]
fn matrix_intent_recorded_nothing_staged() {
    run_seam("ws-restore:intent-recorded-nothing-staged");
}
#[test]
fn matrix_registration_named_nothing_staged() {
    run_seam("ws-restore:registration-named-nothing-staged");
}
#[test]
fn matrix_files_written_unverified() {
    run_seam("ws-restore:files-written-unverified");
}
#[test]
fn matrix_staged_recorded_unplaced() {
    run_seam("ws-restore:staged-recorded-unplaced");
}
#[test]
fn matrix_placed_record_unfinished() {
    run_seam("ws-restore:placed-record-unfinished");
}
#[test]
fn matrix_registering_recorded() {
    run_seam("ws-restore:registering-recorded");
}
#[test]
fn matrix_published() {
    run_seam("ws-restore:published");
}
#[test]
fn matrix_sentinel_written() {
    run_seam("ws-restore:sentinel-written");
}
#[test]
fn matrix_placing_recorded() {
    run_seam("ws-restore:placing-recorded");
}
#[test]
fn matrix_renamed_unrecorded() {
    run_seam("ws-restore:renamed-unrecorded");
}
#[test]
fn matrix_placed_recorded() {
    run_seam("ws-restore:placed-recorded");
}
#[test]
fn matrix_staging_cleared() {
    run_seam("ws-restore:staging-cleared");
}
#[test]
fn matrix_ready_lock_unremoved() {
    run_seam("ws-restore:ready-lock-unremoved");
}

#[test]
fn every_ws_restore_seam_is_in_the_matrix() {
    let mut declared: Vec<&str> = checkpoint_store::seam::WS_RESTORE_CRASH_POINTS.to_vec();
    declared.sort_unstable();
    let mut here = vec![
        "ws-restore:intent-recorded-nothing-staged",
        "ws-restore:registration-named-nothing-staged",
        "ws-restore:files-written-unverified",
        "ws-restore:staged-recorded-unplaced",
        "ws-restore:placed-record-unfinished",
        "ws-restore:registering-recorded",
        "ws-restore:published",
        "ws-restore:sentinel-written",
        "ws-restore:placing-recorded",
        "ws-restore:renamed-unrecorded",
        "ws-restore:placed-recorded",
        "ws-restore:staging-cleared",
        "ws-restore:ready-lock-unremoved",
    ];
    here.sort_unstable();
    assert_eq!(here, declared);
}
