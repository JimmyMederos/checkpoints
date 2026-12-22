//! The Git directory of a recycled worktree is a fresh one's (HAZARDS H205).
//!
//! It is judged by what may stay ([`fate`]): what `git worktree add` makes,
//! and the reflogs of HEAD and its like, which can be the last name of a commit
//! (one amended, or left on a detached HEAD) and which Git takes no setting
//! from. Anything else
//! would be the next agent's too. Either it is known to be safe to drop, or
//! the tree is refused before anything is written, the entry named: a
//! submodule's repository, a series of cherry-picks, another tool's folder.
//!
//! - `config.worktree` (an identity, `core.hooksPath`, ...) becomes the one a
//!   fresh `ws new` writes, or goes. Before the tree is verified, which asks
//!   Git what it ignores and what is changed.
//! - A ref that only this worktree has goes when a branch, a tag or a
//!   remote-tracking ref holds everything it names; if not, the tree is
//!   refused, as it is for the commits of a detached HEAD.
//!
//! The judgement is made at plan time, right before the clearing, and right
//! before the drop, which deletes exactly what that last one named and then
//! judges again. Every step may be done twice, and all are durable before the
//! `head-moved` step is recorded: a run that finds that step has nothing left
//! to do here.

use super::*;
use crate::register::gitio::read_small;

/// What a recycle does with an entry of the worktree's Git directory.
#[derive(Debug, PartialEq)]
enum Fate {
    Stays,
    /// Somebody's `git worktree lock`.
    Lock,
    /// A folder whose entries are judged one by one.
    Within,
    Drops,
    OwnRef,
}

/// The one list. `None`: not known, so the tree is not recycled.
fn fate(path: &str, is_dir: bool) -> Option<Fate> {
    // Its own files, `config.worktree` made anew and `index` replaced later.
    const FRESH: [&str; 5] = ["HEAD", "commondir", "gitdir", "index", WORKTREE_CONFIG];
    // What Git's commands leave behind when they are done or given up, and
    // overwrite the next time: texts for an editor, notes about a merge that
    // is over, names of commits (HEAD's reflog has those that HEAD was at, a
    // fetch brings its own again), none of which keeps an object from being
    // pruned. And the paths a sparse checkout wrote, which are nothing without
    // its settings. What an operation needs to go on is not here.
    const DROPS: [&str; 18] = [
        // Whose worktree it was: the new workspace gets its own.
        crate::registry::worktree::ID_FILE,
        "ADD_EDIT.patch",
        "addp-hunk-edit.diff",
        "COMMIT_EDITMSG",
        "EDIT_DESCRIPTION",
        "NOTES_EDITMSG",
        "REPLACE_EDITOBJ",
        "TAG_EDITMSG",
        "gc.log",
        "SQUASH_MSG",
        "MERGE_MSG",
        "MERGE_MODE",
        "MERGE_RR",
        "AUTO_MERGE",
        "REBASE_HEAD",
        "ORIG_HEAD",
        "FETCH_HEAD",
        "info/sparse-checkout",
    ];
    let beneath = |folders: &[&str]| {
        folders.iter().any(|folder| {
            path.strip_prefix(folder)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
    };
    // With `core.fsmonitor`, a fresh worktree's first `git status` starts its
    // watcher, which goes on watching this folder. `git subtree` never clears
    // its cache, and empties the part it is about to use.
    if beneath(&[
        "fsmonitor--daemon",
        "fsmonitor--daemon.ipc",
        "subtree-cache",
    ]) {
        return Some(Fate::Stays);
    }
    if is_dir {
        // A merge of notes that is over leaves its folder, empty.
        return beneath(&["refs", "logs", "info", "NOTES_MERGE_WORKTREE"]).then_some(Fate::Within);
    }
    if path == "locked" {
        return Some(Fate::Lock);
    }
    // With `core.logAllRefUpdates=always`, the reflogs of `ORIG_HEAD` and its
    // like. They stay as HEAD's does, and for its reason: Git keeps what they
    // name, also when the ref itself is gone.
    let like_head = |name: &str| name.bytes().all(|b| b.is_ascii_uppercase() || b == b'_');
    if path.strip_prefix("logs/").is_some_and(like_head) {
        return Some(Fate::Stays);
    }
    // Part of a split index: the old one needs it until it is replaced, and
    // Git removes it when it has not been used for a while.
    if FRESH.contains(&path) || path.starts_with("sharedindex.") {
        return Some(Fate::Stays);
    }
    // A `config.worktree` that a killed run had not put in place.
    let ours = path.starts_with("write-") && path.ends_with(".tmp") && !path.contains('/');
    if DROPS.contains(&path) || ours {
        return Some(Fate::Drops);
    }
    // Git keeps these for each worktree. (`logs/refs/...` is not here: a ref's
    // older values can be the last names of commits.)
    beneath(&["refs/worktree", "refs/bisect", "refs/rewritten"]).then_some(Fate::OwnRef)
}

/// What a recycle drops of a worktree's Git directory, by path below it.
#[derive(Default, Debug, PartialEq)]
pub(super) struct Judged {
    files: Vec<String>,
    /// Each with the text it had. Read from the folder: `git for-each-ref`
    /// says nothing of a symbolic ref that leads nowhere.
    refs: Vec<(String, String)>,
}

/// The object that the ref file `text` names; `None` for a symbolic ref, which
/// holds nothing itself. `Err`: it is not a ref.
fn object_of(text: &str) -> Result<Option<&str>, ()> {
    let text = text.trim_end();
    if text.starts_with("ref:") {
        return Ok(None);
    }
    let hex = text.bytes().all(|b| b.is_ascii_hexdigit());
    (hex && matches!(text.len(), 40 | 64))
        .then_some(Some(text))
        .ok_or(())
}

/// Refuse the worktree at `tree` while somebody has it locked: the reason of
/// the lock in its Git directory `admin` is not `own`.
pub(super) fn refuse_a_lock(
    tree: &Path,
    admin: &Path,
    own: Option<&str>,
    again: &str,
) -> Result<(), CheckpointError> {
    if staging::gone(&admin.join("locked")) {
        return Ok(());
    }
    let reason = crate::restore::git::lock_reason_of(admin);
    if reason.is_some() && reason.as_deref() == own {
        return Ok(());
    }
    Err(fail(
        "ws/worktree-locked",
        format!(
            "the git worktree {} is locked (`git worktree lock`{}): it is not to be touched. If \
             that is over, unlock it (`git worktree unlock`), then {again}",
            tree.display(),
            match reason.as_deref() {
                None | Some("") => String::new(),
                Some(why) => format!(", reason: {why}"),
            }
        ),
    ))
}

/// Judge everything in the Git directory `admin` of the worktree at `tree`.
/// `own_lock`: the reason of a lock that may be there. `again`: what to do
/// after a refusal has been seen to.
pub(super) fn judge_worktree_state(
    tree: &Path,
    admin: &Path,
    own_lock: Option<&str>,
    again: &str,
) -> Result<Judged, CheckpointError> {
    refuse_a_lock(tree, admin, own_lock, again)?;
    let (judged, refused) = look_at_worktree_state(tree, admin, again)?;
    match refused.into_iter().next() {
        Some(first) => Err(first),
        None => Ok(judged),
    }
}

/// [`judge_worktree_state`] with every refusal there is, but for a lock of the
/// worktree.
pub(super) fn look_at_worktree_state(
    tree: &Path,
    admin: &Path,
    again: &str,
) -> Result<(Judged, Vec<CheckpointError>), CheckpointError> {
    let cannot = |why: String| {
        fail(
            "ws/cannot-tell",
            format!(
                "what is in {}, the Git directory of the worktree {}, could not be read: {why}",
                admin.display(),
                tree.display()
            ),
        )
    };
    let unknown = |path: &str| {
        let what = match path.split('/').next().unwrap_or(path) {
            "modules" => {
                "a submodule's repository, whose hooks would run and which may hold commits that \
                 were never pushed"
            }
            "logs" => "the older values of a ref, which may alone name commits",
            _ => "not known to be safe to drop",
        };
        fail(
            "ws/recycle-git-entry",
            format!(
                "{path} is in {}, the Git directory of the worktree {}. A new worktree has none: \
                 it is {what}. If a Git operation left it, finish or abort that; else move it \
                 away if you need it, or remove it. Then {again}",
                admin.display(),
                tree.display()
            ),
        )
    };
    let mut judged = Judged::default();
    let mut refused = Vec::new();
    let mut folders = vec![String::new()];
    while let Some(folder) = folders.pop() {
        let listed = staging::listed(&admin.join(&folder)).map_err(|e| cannot(e.to_string()))?;
        for name in listed.unwrap_or_default() {
            let shown = name.to_string_lossy();
            let path = match folder.as_str() {
                "" => shown.to_string(),
                _ => format!("{folder}/{shown}"),
            };
            if name.to_str().is_none() {
                refused.push(unknown(&path));
                continue;
            }
            let at = admin.join(&path);
            let kind = match std::fs::symlink_metadata(&at) {
                Ok(meta) => meta.file_type(),
                Err(err) if staging::is_gone(&err) => continue,
                Err(err) => return Err(cannot(format!("{path}: {err}"))),
            };
            if !kind.is_dir() && path.ends_with(".lock") {
                refused.push(git_locked(&at, tree, again));
                continue;
            }
            match fate(&path, kind.is_dir()) {
                // A link is none of Git's, and leads elsewhere.
                _ if kind.is_symlink() => refused.push(unknown(&path)),
                None => refused.push(unknown(&path)),
                Some(Fate::Stays | Fate::Lock) => {}
                Some(Fate::Within) => folders.push(path),
                Some(Fate::Drops) => judged.files.push(path),
                Some(Fate::OwnRef) => match read_small(&at).map_err(cannot)? {
                    Some(text) if object_of(&text).is_ok() => judged.refs.push((path, text)),
                    Some(_) => refused.push(unknown(&path)),
                    None => {}
                },
            }
        }
    }
    judged.files.sort();
    judged.refs.sort();
    for (name, text) in &judged.refs {
        let Ok(Some(object)) = object_of(text) else {
            continue;
        };
        let held = crate::reclaim::vcs::held(tree, object)
            .map_err(|err| cannot(format!("what {name} names: {}", err.reason())))?;
        if !held {
            refused.push(fail(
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
    Ok((judged, refused))
}

/// Which settings of the worktree's `config.worktree` a recycle drops, if any,
/// by name: a value can be a secret.
pub(super) fn dropped_settings(
    project: &Path,
    common: &Path,
    admin: &Path,
) -> Result<Option<String>, CheckpointError> {
    let cannot = |why: String| {
        fail(
            "ws/cannot-tell",
            format!("the worktree's own Git settings could not be read: {why}"),
        )
    };
    let settings = |text: Option<String>| -> Result<BTreeSet<String>, CheckpointError> {
        let Some(text) = text else {
            return Ok(BTreeSet::new());
        };
        let args = ["config", "--file", "-", "--list", "-z"];
        let input = Some(text.into_bytes());
        let out = crate::git::run_raw(common, &[], &[], None, input, &args)
            .map_err(|err| cannot(err.reason()))?;
        if out.code != 0 {
            return Err(cannot(crate::git::failure_line(&out.stderr).to_string()));
        }
        let listed = String::from_utf8_lossy(&out.stdout).into_owned();
        Ok(listed.split_terminator('\0').map(String::from).collect())
    };
    let old = settings(read_small(&admin.join(WORKTREE_CONFIG)).map_err(cannot)?)?;
    if old.is_empty() {
        return Ok(None);
    }
    let fresh = crate::register::admin::fresh_worktree_config(project, common).map_err(cannot)?;
    let fresh = settings(fresh)?;
    let names: BTreeSet<&str> = old
        .difference(&fresh)
        .map(|setting| setting.split('\n').next().unwrap_or_default())
        .collect();
    let names: Vec<&str> = names.into_iter().collect();
    Ok((!names.is_empty()).then(|| {
        format!(
            "the previous agent's own Git settings ({WORKTREE_CONFIG}) are dropped, not saved: {}",
            names.join(", ")
        )
    }))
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
        // Recorded, for the report of a run that goes on after this one: once
        // the file is renewed nothing else tells.
        if let Some(note) = dropped_settings(&self.project, &common, &admin)? {
            self.update_old(|r| {
                if let Some(info) = r.recycle.as_mut() {
                    info.add_note(&note);
                }
                Ok(())
            })?;
            if !self.notes.contains(&note) {
                self.notes.push(note);
            }
        }
        let wanted = crate::register::admin::fresh_worktree_config(&self.project, &common)
            .map_err(failed)?;
        match wanted {
            Some(text) => {
                let dir = PlatformRootedDir::open(&admin)?;
                dir.durable_write(WORKTREE_CONFIG, text.as_bytes(), PublishOptions::DURABLE)?;
            }
            None => remove_left(&admin, WORKTREE_CONFIG).map_err(|e| failed(e.to_string()))?,
        }
        Ok(())
    }

    /// Judge the worktree's Git directory `admin` for the last time and drop
    /// what a fresh one does not have.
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
        let judged = judge_worktree_state(&tree, admin, None, &self.then_again())?;
        checkpoint_store::seam::pause_point("ws-recycle:worktree-state-judged");
        for (name, text) in &judged.refs {
            drop_ref(admin, name, text).map_err(|e| failed(format!("{name}: {e}")))?;
        }
        for name in &judged.files {
            remove_left(admin, name).map_err(|e| failed(format!("{name}: {e}")))?;
        }
        let since = judge_worktree_state(&tree, admin, None, &self.then_again())?;
        if since != Judged::default() {
            let names = since.refs.into_iter().map(|(name, _)| name);
            let names: Vec<String> = names.chain(since.files).collect();
            return Err(failed(format!(
                "{} was made there meanwhile, and is kept. When what made it is done, {}",
                names.join(", "),
                self.then_again()
            )));
        }
        if !judged.refs.is_empty() {
            let named = |(name, text): &(String, String)| match object_of(text) {
                Ok(Some(object)) => format!("{name} ({})", short(object)),
                _ => format!("{name} (symbolic)"),
            };
            let names: Vec<String> = judged.refs.iter().map(named).collect();
            self.notes.push(format!(
                "dropped the refs that only {}'s worktree had; branches, tags or remotes hold \
                 what they named: {}",
                self.old.name,
                names.join(", ")
            ));
        }
        Ok(())
    }
}

/// Delete the ref `name` of `admin` while its file is still `judged`, under
/// the lock Git takes to change it.
fn drop_ref(admin: &Path, name: &str, judged: &str) -> std::io::Result<()> {
    use checkpoint_fs::wait_limit;
    let path = admin.join(name);
    let lock = admin.join(format!("{name}.lock"));
    // waits: no, it makes a new file.
    let made = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)?;
    drop(made);
    let dropped = match read_small(&path) {
        Ok(Some(now)) if now == judged => wait_limit::bounded(|| std::fs::remove_file(&path)),
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err(std::io::Error::other(
            "it was changed meanwhile, and is kept",
        )),
        Err(why) => Err(std::io::Error::other(why)),
    };
    wait_limit::bounded(|| std::fs::remove_file(&lock))?;
    dropped?;
    sync_path(path.parent().unwrap_or(admin))
}

/// Remove the file `name` of `admin`, if it is there, durably.
fn remove_left(admin: &Path, name: &str) -> std::io::Result<()> {
    let path = admin.join(name);
    match checkpoint_fs::wait_limit::bounded(|| std::fs::remove_file(&path)) {
        Ok(()) => sync_path(path.parent().unwrap_or(admin)),
        Err(err) if staging::is_gone(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_is_listed_stays_or_goes() {
        let told = |path: &str| (fate(path, false), fate(path, true));
        assert_eq!(told("HEAD"), (Some(Fate::Stays), None));
        assert_eq!(told("ORIG_HEAD"), (Some(Fate::Drops), None));
        assert_eq!(told("ckpt-id"), (Some(Fate::Drops), None));
        assert_eq!(told("refs/worktree/a/b").0, Some(Fate::OwnRef));
        assert_eq!(told("logs/refs"), (None, Some(Fate::Within)));
        assert_eq!(told("logs/ORIG_HEAD").0, Some(Fate::Stays));
        assert_eq!(told("logs/refs/worktree/a").0, None);
        assert_eq!(told("NOTES_MERGE_WORKTREE/a").0, None);
        assert_eq!(told("locked"), (Some(Fate::Lock), None));
        for unknown in ["modules", "sequencer", "BISECT_START", "refsx", "hooks"] {
            assert_eq!(told(unknown), (None, None), "{unknown}");
        }
        assert_eq!(told("refs/heads/x").0, None);
        assert_eq!(told("info/write-1-2.tmp").0, None);
    }

    #[test]
    fn a_ref_file_is_an_object_or_symbolic() {
        let hex = "a".repeat(40);
        assert_eq!(object_of(&format!("{hex}\n")), Ok(Some(hex.as_str())));
        assert_eq!(object_of("ref: refs/heads/none\n"), Ok(None));
        for garbled in ["", "aaaa\n", "left\n"] {
            assert_eq!(object_of(garbled), Err(()), "{garbled:?}");
        }
    }
}
