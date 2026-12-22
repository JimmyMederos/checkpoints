//! The per-worktree Git state of the previous agent, which a fresh worktree
//! does not have and a recycled one must not keep (HAZARDS H205).
//!
//! - `config.worktree` (an identity, `core.hooksPath`, ...) becomes the one a
//!   fresh `ws new` writes, or goes. Before the tree is verified: that asks
//!   Git what it ignores, which `core.excludesFile` has a say in.
//! - The refs only this worktree has go, once everything they name is held by a
//!   branch, a tag or a remote-tracking ref. If not, the tree is refused, as it
//!   is for the commits of a detached HEAD: at plan time, right before the
//!   clearing, and right before they go.
//! - So do the files a later Git command would take for its own ([`LEFT`]).
//!
//! HEAD's reflog stays: it can be the last name of a commit (one amended or
//! left on a detached HEAD), and Git takes no setting from it.
//!
//! Every step may be done twice, and all are durable before the `head-moved`
//! step is recorded: a run that finds that step has nothing left to do here.

use super::*;

/// What `git for-each-ref` lists of the refs that each worktree has its own of.
const PER_WORKTREE_REFS: [&str; 3] = ["refs/worktree", "refs/bisect", "refs/rewritten"];

/// Files of a worktree's Git directory that Git reads again: which paths a
/// checkout writes, a commit message to begin with, what `ORIG_HEAD` and
/// `FETCH_HEAD` name.
const LEFT: [&str; 9] = [
    "info/sparse-checkout",
    "SQUASH_MSG",
    "MERGE_MSG",
    "MERGE_MODE",
    "MERGE_RR",
    "AUTO_MERGE",
    "REBASE_HEAD",
    "ORIG_HEAD",
    "FETCH_HEAD",
];

/// The refs only the worktree at `tree` has, with the object each names. One
/// that Git cannot read is no answer.
fn worktree_refs(tree: &Path) -> Result<Vec<(String, String)>, CheckpointError> {
    let cannot = |why: String| {
        fail(
            "ws/cannot-tell",
            format!(
                "the refs of the worktree {} could not be read: {why}",
                tree.display()
            ),
        )
    };
    let mut args = vec!["for-each-ref", "--format=%(objectname) %(refname)"];
    args.extend(PER_WORKTREE_REFS);
    let out = crate::git::run_raw(tree, &[], &[], None, None, &args)
        .map_err(|err| cannot(err.reason()))?;
    if out.code != 0 || !out.stderr.trim().is_empty() {
        return Err(cannot(crate::git::failure_line(&out.stderr).to_string()));
    }
    let listed = String::from_utf8_lossy(&out.stdout).into_owned();
    listed
        .lines()
        .map(|line| match line.split_once(' ') {
            Some((object, name)) => Ok((name.to_string(), object.to_string())),
            None => Err(cannot(format!("git said {line:?}"))),
        })
        .collect()
}

/// Is everything `objects` name held by a branch, a tag or a remote-tracking
/// ref?
fn held(tree: &Path, objects: &[&str]) -> Result<bool, CheckpointError> {
    let input = objects.join("\n") + "\n";
    let mut args = vec!["rev-list", "--objects", "--stdin", "--not"];
    args.extend(["--branches", "--tags", "--remotes"]);
    let cannot = |why: String| {
        fail(
            "ws/cannot-tell",
            format!(
                "whether a branch holds what the refs of the worktree {} name could not be \
                 told: {why}",
                tree.display()
            ),
        )
    };
    let out = crate::git::run_raw(tree, &[], &[], None, Some(input.into_bytes()), &args)
        .map_err(|err| cannot(err.reason()))?;
    if out.code != 0 {
        return Err(cannot(crate::git::failure_line(&out.stderr).to_string()));
    }
    Ok(out.stdout.is_empty())
}

/// Refuse a worktree (its Git directory at `admin`) with state that a recycle
/// would lose: an operation `git status` still shows in progress, or a ref of
/// its own that alone names something. `again`: what to do after that.
pub(super) fn worktree_state_check(
    tree: &Path,
    admin: &Path,
    again: &str,
) -> Result<(), CheckpointError> {
    // Not among what `git::in_progress` looks at: what is left of a series
    // whose current step was reset, and changes a merge set aside.
    for (name, what) in [
        ("sequencer", "cherry-pick or revert of several commits"),
        ("MERGE_AUTOSTASH", "merge that set changes aside"),
    ] {
        if !staging::gone(&admin.join(name)) {
            return Err(fail(
                "ws/vcs-in-progress",
                format!(
                    "a {what} is in progress in {} ({name}); finish or abort it, then {again}",
                    tree.display()
                ),
            ));
        }
    }
    let refs = worktree_refs(tree)?;
    let objects: Vec<&str> = refs.iter().map(|(_, object)| object.as_str()).collect();
    if refs.is_empty() || held(tree, &objects)? {
        return Ok(());
    }
    for (name, object) in &refs {
        if !held(tree, &[object])? {
            return Err(fail(
                "ws/worktree-ref-commits",
                format!(
                    "{name}, a ref that only the worktree {} has, names work that no branch, tag \
                     or remote holds; a recycle drops such refs. Make a branch for it ({}), or \
                     delete the ref, then {again}",
                    tree.display(),
                    branch_command(tree, name),
                ),
            ));
        }
    }
    // Held one by one: a branch came meanwhile.
    Ok(())
}

impl Run<'_> {
    /// Make the tree's `config.worktree` what `ws new` gives a fresh one.
    pub(super) fn renew_worktree_config(&mut self) -> Result<(), CheckpointError> {
        let info = self.info();
        let common = PathBuf::from(&info.common_dir);
        if info.git_step.as_deref() == Some(GIT_HEAD_MOVED) {
            return Ok(()); // Done by the run that recorded it.
        }
        let Some(admin) = registration_of(&self.tree_path.join(".git"), &common) else {
            return Ok(()); // The switch refuses it.
        };
        let failed = |why: String| {
            fail(
                "ws/recycle-git-failed",
                format!(
                    "the worktree's own Git settings ({}) could not be made a new worktree's: \
                     {why}",
                    admin.join(WORKTREE_CONFIG).display()
                ),
            )
        };
        let wanted = crate::register::admin::fresh_worktree_config(&self.project, &common)
            .map_err(failed)?;
        let there = !staging::gone(&admin.join(WORKTREE_CONFIG));
        match wanted {
            Some(text) => {
                let dir = PlatformRootedDir::open(&admin)?;
                dir.durable_write(WORKTREE_CONFIG, text.as_bytes(), PublishOptions::DURABLE)?;
            }
            None if there => {
                remove_left(&admin, &[WORKTREE_CONFIG]).map_err(|e| failed(e.to_string()))?
            }
            None => {}
        }
        Ok(())
    }

    /// Drop the refs that only this worktree has, just judged by
    /// [`worktree_state_check`], and [`LEFT`].
    pub(super) fn drop_worktree_state(&mut self, admin: &Path) -> Result<(), CheckpointError> {
        let tree = self.tree_path.clone();
        let failed = |why: String| {
            fail(
                "ws/recycle-git-failed",
                format!(
                    "what the previous agent left in {} could not be removed: {why}",
                    admin.display()
                ),
            )
        };
        let refs = worktree_refs(&tree)?;
        if !refs.is_empty() {
            // Each only while it names what was judged, and a symbolic one
            // itself, never the branch it leads to.
            let input: String = refs
                .iter()
                .map(|(name, object)| format!("delete {name} {object}\n"))
                .collect();
            let out = crate::git::run_raw(
                &tree,
                &["core.hooksPath=/dev/null"],
                &[],
                None,
                Some(input.into_bytes()),
                &["update-ref", "--no-deref", "--stdin"],
            )
            .map_err(|err| failed(err.reason()))?;
            if out.code != 0 {
                return Err(failed(crate::git::failure_line(&out.stderr).to_string()));
            }
            sync_dirs_under(&admin.join("refs")).map_err(|e| failed(e.to_string()))?;
            let names: Vec<String> = refs
                .iter()
                .map(|(name, object)| format!("{name} ({})", short(object)))
                .collect();
            self.notes.push(format!(
                "dropped the refs that only {}'s worktree had; branches, tags or remotes hold \
                 what they named: {}",
                self.old.name,
                names.join(", ")
            ));
        }
        remove_left(admin, &LEFT).map_err(|e| failed(e.to_string()))
    }
}

/// Remove the files `names` of `admin` that are there, durably.
fn remove_left(admin: &Path, names: &[&str]) -> std::io::Result<()> {
    for name in names {
        let path = admin.join(name);
        match checkpoint_fs::wait_limit::bounded(|| std::fs::remove_file(&path)) {
            Ok(()) => sync_path(path.parent().unwrap_or(admin))?,
            Err(err) if staging::is_gone(&err) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Flush `dir` and every directory beneath it: Git does not when it removes a
/// ref.
fn sync_dirs_under(dir: &Path) -> std::io::Result<()> {
    if staging::gone(dir) {
        return Ok(()); // Another ref backend.
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sync_dirs_under(&entry.path())?;
        }
    }
    sync_path(dir)
}
