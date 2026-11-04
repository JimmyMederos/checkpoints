//! The `ws restore` resume matrix (docs/HAZARDS.md H155): every crash seam,
//! for a plain tree, a linked git worktree, and a linked worktree restored
//! `--to` a path under a `.ckpt-*` parent, times every owner action in
//! `resume_matrix::ACTIONS`, then what an owner runs next: `ws list` (a
//! read), the restore again, `--abandon` if that refused, `ws release` if
//! the workspace is ready, and every shell command ckpt printed, followed as
//! printed. Each cell keeps the rules R1–R6 in `cli/resume_matrix.rs`.
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

#[path = "cli/ws_restore_support.rs"]
mod support;

#[path = "cli/resume_matrix.rs"]
mod matrix;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use matrix::{Action, ACTIONS};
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
}

fn world(tag: &str, kind: Kind) -> World {
    let sb = Sandbox::new(tag);
    if kind == Kind::Plain {
        let tree = sb.tree("alpha");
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
    let id = sb.adopt(&tree);
    let out = sb.ckpt(&["ws", "reclaim", "wt1", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let (target, to) = if kind == Kind::GitDotted {
        let to = sb.0.join(".ckpt-mine").join("wt1");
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
    matrix::bounded(ckpt_command(&w.sb, args), Duration::from_secs(limit))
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
    let owner = matrix::act(&git_run, action, &proj, &w.target, "owner-branch")?;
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
    if code != 0 && record_state(&w.sb, &w.id) == "restoring" {
        let (abandon, out2) = ckpt(&w, &["ws", "restore", w.name, "--abandon"], 120);
        said.push(out2.clone());
        way_out.push_str(&format!(", --abandon {abandon}"));
        // A git step that failed for a reason outside ckpt (here a gitdir
        // the owner made read-only) keeps the record and says git's words;
        // the way out is to fix that and run it again, which must finish.
        if record_state(&w.sb, &w.id) == "restoring"
            && action == Action::ReadOnlyGitdir
            && out.contains("[ws/restore-git-unfinished]")
            && out.contains("Permission denied")
        {
            for entry in std::fs::read_dir(common.join("worktrees"))
                .into_iter()
                .flatten()
                .flatten()
            {
                let gitdir = entry.path().join("gitdir");
                if gitdir.is_file() {
                    support::chmod(&gitdir, 0o644);
                }
            }
            let (again, out3) = ckpt(&w, &restore_args(&w, &["--yes"]), 120);
            said.push(out3.clone());
            way_out.push_str(&format!(", fixed and rerun {again}"));
        }
        if record_state(&w.sb, &w.id) == "restoring" {
            broken.push(format!("{name}: R3 no way out: {out}\n---\n{out2}"));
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
    broken.extend(matrix::follow(
        &git_run, &proj, &w.target, &owner, &said, &name,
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
fn matrix_git_registered_unmoved() {
    run_seam("ws-restore:git-registered-unmoved");
}
#[test]
fn matrix_git_attached_record_unfinished() {
    run_seam("ws-restore:git-attached-record-unfinished");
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
        "ws-restore:files-written-unverified",
        "ws-restore:staged-recorded-unplaced",
        "ws-restore:placed-record-unfinished",
        "ws-restore:git-registered-unmoved",
        "ws-restore:git-attached-record-unfinished",
        "ws-restore:ready-lock-unremoved",
    ];
    here.sort_unstable();
    assert_eq!(here, declared);
}
