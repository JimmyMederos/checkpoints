//! Independent R1–R8 oracle, used unchanged with historical product revisions.

use super::worlds::{self, World, run, snapshot, string};
use checkpoint_format::JsonValue;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[path = "actions.rs"]
mod actions;
#[path = "rules.rs"]
mod rules;

pub use actions::Action;

pub struct Outcome {
    pub applicable: bool,
    /// The requested action finished, rather than only being attempted.
    pub action_completed: bool,
    pub action_diagnostic: Option<String>,
    pub skipped: Option<String>,
    pub broken: Vec<String>,
    pub output: String,
}

fn record(w: &World) -> Result<Option<JsonValue>, String> {
    let records = w.records()?;
    let matching: Vec<_> = records
        .into_iter()
        .filter(|r| string(r, &["name"]) == Some(w.name()))
        .collect();
    if matching.len() > 1 {
        return Err("multiple records claim workspace name".into());
    }
    Ok(matching.into_iter().next())
}

fn state(record: Option<&JsonValue>) -> &str {
    record
        .and_then(|r| string(r, &["state"]))
        .unwrap_or("absent")
}

fn unfinished(record: Option<&JsonValue>) -> bool {
    matches!(state(record), "creating" | "restoring")
}

fn ckpt(w: &World, args: &[&str], said: &mut Vec<String>) -> i32 {
    let out = run(w.ckpt_command(args));
    said.push(format!(
        "ckpt {} => {}\n{}",
        args.join(" "),
        out.code,
        out.text
    ));
    out.code
}

fn snapshot_difference(w: &World, action: Action, owner: &actions::Owner) -> Vec<String> {
    if action == Action::DeleteTree {
        return Vec::new();
    }
    let actual = match snapshot(&w.target) {
        Ok(actual) => actual,
        Err(e) => return vec![format!("R8 target cannot be snapshotted: {e}")],
    };
    let mut expected = w.expected.clone();
    for (path, bytes) in &owner.files {
        expected.insert(
            path.strip_prefix(&w.target).unwrap().to_owned(),
            worlds::Entry::File(*owner.file_modes.get(path).unwrap(), bytes.clone()),
        );
    }
    if actual == expected {
        return Vec::new();
    }
    let paths: BTreeSet<_> = actual.keys().chain(expected.keys()).collect();
    let changed: Vec<_> = paths
        .into_iter()
        .filter(|p| actual.get(*p) != expected.get(*p))
        .map(|p| p.display().to_string())
        .collect();
    vec![format!(
        "{} exact checkout/pre-reclaim snapshot mismatch: {changed:?}",
        if action == Action::Nothing {
            "R8"
        } else {
            "R1"
        }
    )]
}

fn ready_git(w: &World, owner: &actions::Owner) -> Vec<String> {
    let mut broken = Vec::new();
    if !actions::git_works(w) {
        return vec!["R7 ready attached workspace has no working git".into()];
    }
    let expected_head = owner.commit.as_deref().unwrap_or(&w.planned_head);
    for (dir, rev, label) in [
        (w.target.as_path(), "HEAD", "worktree HEAD"),
        (w.project.as_path(), w.planned_ref.as_str(), "planned ref"),
    ] {
        let out = w.git(dir, &["rev-parse", "--verify", rev]);
        if out.code != 0 || out.text.trim() != expected_head {
            broken.push(format!(
                "R7 {label} differs from expected {expected_head}: {}",
                out.text
            ));
        }
    }
    let branch = w.git(&w.target, &["symbolic-ref", "-q", "HEAD"]);
    if branch.code != 0 || branch.text.trim() != w.planned_ref {
        broken.push(format!(
            "R7 attached HEAD names the wrong ref: {}",
            branch.text
        ));
    }
    // Compare against independently planned HEAD, never the index left by the
    // crash. A one-entry index from owner `git add` must expose all deletions.
    let cached = w.git(
        &w.target,
        &["diff", "--cached", "--name-only", "-z", "HEAD"],
    );
    let cached_paths: BTreeSet<_> = cached.text.split('\0').filter(|p| !p.is_empty()).collect();
    let allowed_cached: BTreeSet<_> = owner.staged.iter().map(String::as_str).collect();
    if cached.code != 0 || cached_paths != allowed_cached {
        broken.push(format!(
            "R7 cached diff contains paths other than owner's staged path: {:?} (exit {})",
            cached.text, cached.code
        ));
    }
    if let Some(commit) = &owner.commit {
        let changed = w.git(
            &w.project,
            &["diff", "--name-only", "-z", &w.planned_head, commit],
        );
        if changed.code != 0 || changed.text != "owner-commit.txt\0" {
            broken.push(format!(
                "R7 owner commit records unexpected changes relative to planned HEAD: {:?}",
                changed.text
            ));
        }
    }
    let status = w.git(
        &w.target,
        &["status", "--porcelain=v1", "--untracked-files=all", "-z"],
    );
    let mut allowed: BTreeSet<_> = w.status_paths.iter().map(String::as_str).collect();
    for (path, _) in &owner.files {
        allowed.insert(path.strip_prefix(&w.target).unwrap().to_str().unwrap());
    }
    let unexpected: Vec<_> = status
        .text
        .split('\0')
        .filter(|p| !p.is_empty())
        .filter(|p| p.len() < 4 || !allowed.contains(&p[3..]))
        .collect();
    if status.code != 0 || !unexpected.is_empty() {
        broken.push(format!(
            "R7 git status lists unexpected paths: {:?} (exit {})",
            status.text, status.code
        ));
    }
    broken
}

fn refs_kept(w: &World, owner: &actions::Owner) -> Vec<String> {
    let out = w.git(
        &w.project,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    );
    if out.code != 0 {
        return vec![format!(
            "R1 cannot inspect pre-existing refs after follow-up: {}",
            out.text
        )];
    }
    let after: BTreeMap<_, _> = out
        .text
        .lines()
        .filter_map(|line| line.split_once(' '))
        .collect();
    w.refs_before
        .iter()
        .filter_map(|(name, oid)| {
            if name == &w.planned_ref && owner.commit.is_some() {
                return None;
            }
            (after.get(name.as_str()).copied() != Some(oid.as_str()))
                .then(|| format!("R1 pre-existing ref moved/disappeared: {name} {oid}"))
        })
        .collect()
}

/// Apply one owner action and all follow-ups. Inapplicable actions return an
/// explicit reason; runners must not count these as checked action cells.
pub fn check(w: &World, action: Action) -> Outcome {
    let mut outcome = Outcome {
        applicable: true,
        action_completed: false,
        action_diagnostic: None,
        skipped: None,
        broken: Vec::new(),
        output: String::new(),
    };
    let at_kill = match record(w) {
        Ok(record) => record,
        Err(err) => {
            outcome
                .broken
                .push(format!("R3 invalid durable registry after kill: {err}"));
            return outcome;
        }
    };
    let ready_at_kill = state(at_kill.as_ref()) == "ready";
    let owner = match actions::apply(w, action) {
        Ok(owner) => owner,
        Err(reason) => {
            outcome.applicable = false;
            outcome.skipped = Some(reason);
            return outcome;
        }
    };
    outcome.action_completed = owner.completed;
    outcome.action_diagnostic = owner.refusal.clone();
    let mut said = Vec::new();
    let before_reads = rules::read_state(w);
    for args in [
        &["ws", "list"][..],
        &["ws", "reclaim", w.name(), "--dry-run", "--json"][..],
    ] {
        let code = ckpt(w, args, &mut said);
        if matches!(code, -9 | -1 | 124 | 137) {
            outcome
                .broken
                .push(format!("R5 read timed out or died: {args:?}"));
        }
    }
    let after_reads = rules::read_state(w);
    if before_reads.is_err() || after_reads.is_err() || before_reads != after_reads {
        let changed: Vec<_> = match (&before_reads, &after_reads) {
            (Ok(before), Ok(after)) => {
                let paths: BTreeSet<_> = before.keys().chain(after.keys()).collect();
                paths
                    .into_iter()
                    .filter(|path| before.get(*path) != after.get(*path))
                    .map(|path| {
                        path.strip_prefix(&w.base)
                            .unwrap_or(path)
                            .display()
                            .to_string()
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        outcome.broken.push(format!(
            "R5 read changed owned-world content/type/mode: paths={changed:?}, before={:?} after={:?}",
            before_reads.as_ref().err(),
            after_reads.as_ref().err()
        ));
    }

    let resume = if w.kind.is_new() {
        vec!["ws", "new", "agent", "--continue"]
    } else {
        vec!["ws", "restore", "tree", "--yes"]
    };
    let resumed = ckpt(w, &resume, &mut said);
    let mut now = record(w).unwrap_or_else(|err| {
        outcome
            .broken
            .push(format!("R3 registry unreadable after resume: {err}"));
        None
    });
    // A kill can precede the first durable intent. `--continue` correctly has
    // nothing to resume; the normal command must still be retryable.
    if w.kind.is_new() && now.is_none() && action == Action::Nothing {
        let out = run(w.command());
        said.push(format!(
            "retry initial ws new => {}\n{}",
            out.code, out.text
        ));
        now = record(w).unwrap_or_else(|err| {
            outcome
                .broken
                .push(format!("R3 registry unreadable after initial retry: {err}"));
            None
        });
    }
    if matches!(resumed, -9 | -1 | 124 | 137) {
        outcome.broken.push("R3 resume timed out or died".into());
    }

    // Inspect ready records BEFORE release/abandon can erase evidence. Ready at
    // kill also counts: --continue may legitimately refuse an already-ready run.
    if state(now.as_ref()) == "ready" {
        if w.kind.is_new() {
            let intended = if w.kind == worlds::Kind::NewFast {
                "fast"
            } else {
                "git"
            };
            if now.as_ref().and_then(|r| string(r, &["create", "method"])) != Some(intended) {
                outcome.broken.push(format!(
                    "R8 fixture did not exercise intended {intended} creation path"
                ));
            }
        }
        let attached = w.kind.is_new()
            || now.as_ref().and_then(|r| string(r, &["restore", "git"])) == Some("attached");
        if owner.commit.is_some() && !ready_at_kill && attached {
            outcome
                .broken
                .push("R2 finished attached on a tree whose owner moved HEAD".into());
        }
        if w.kind.has_git() && action != Action::DeleteTree {
            if !w.kind.is_new()
                && now.as_ref().and_then(|r| string(r, &["restore", "git"])) != Some("attached")
            {
                if action == Action::Nothing {
                    outcome
                        .broken
                        .push("R8 untouched linked restore finished without attached git".into());
                }
            } else {
                outcome.broken.extend(ready_git(w, &owner));
            }
        }
        outcome
            .broken
            .extend(snapshot_difference(w, action, &owner));
    } else if action == Action::Nothing {
        outcome.broken.push(format!(
            "R8 untouched run did not become ready (state {})",
            state(now.as_ref())
        ));
    }

    if unfinished(now.as_ref()) {
        let abandon = if w.kind.is_new() {
            vec!["ws", "new", "agent", "--abandon"]
        } else {
            vec!["ws", "restore", "tree", "--abandon"]
        };
        ckpt(w, &abandon, &mut said);
        now = record(w).unwrap_or_else(|err| {
            outcome
                .broken
                .push(format!("R3 registry unreadable after abandon: {err}"));
            None
        });
        if unfinished(now.as_ref()) {
            outcome.broken.push(format!(
                "R3 no way out; record remains {}",
                state(now.as_ref())
            ));
        }
    }
    // Marker ownership must still hold before the release that removes it.
    if w.target.join(".checkpoint-workspace").exists() {
        let named = now.as_ref().is_some_and(|r| {
            string(r, &["path"]).map(Path::new) == Some(w.target.as_path())
                && !matches!(state(Some(r)), "reclaimed" | "recycled")
        });
        if !named {
            outcome
                .broken
                .push("R2 marker remains in a tree no live record names".into());
        }
    }
    outcome.broken.extend(actions::kept(w, &owner));
    if state(now.as_ref()) == "ready" {
        let code = ckpt(w, &["ws", "release", w.name()], &mut said);
        if code != 0 {
            outcome
                .broken
                .push(format!("R4 next writing verb ws release failed ({code})"));
        }
    }
    let locks = rules::locks(w);
    if !locks.is_empty() {
        outcome.broken.push(format!(
            "R4 ckpt locks remain after way out/ready release: {locks:?}"
        ));
    }
    outcome.broken.extend(actions::kept(w, &owner));
    outcome.broken.extend(refs_kept(w, &owner));
    outcome.broken.extend(rules::advice(w, &owner, &said));
    outcome.broken.extend(
        refs_kept(w, &owner)
            .into_iter()
            .map(|failure| format!("{failure} (after printed advice)")),
    );
    // Recovery includes the next writing verb and the advice it printed.
    // Keep the earlier ready-state check too: release must not hide a bad tree.
    if action == Action::Nothing && state(now.as_ref()) == "ready" {
        outcome.broken.extend(
            snapshot_difference(w, action, &owner)
                .into_iter()
                .map(|failure| format!("{failure} (after release/advice)")),
        );
    }
    outcome.output = format!(
        "owner action {action:?}: completed={}, diagnostic={:?}\n{}",
        outcome.action_completed,
        outcome.action_diagnostic,
        said.join("\n")
    );
    outcome
}
