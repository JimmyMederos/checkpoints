//! `--continue` and `--abandon` of an interrupted recycle.

use super::*;

/// Is `name` an interrupted recycle (`ws new <name> --continue` resumes it
/// here, not as a plain `ws new`)? The record of the workspace it makes.
pub fn interrupted(registry: &Registry, name: &str) -> Result<Option<Record>, CheckpointError> {
    Ok(registry.list()?.records.into_iter().find(|r| {
        r.name == name
            && r.state == STATE_CREATING
            && r.create
                .as_ref()
                .is_some_and(|c| c.method == METHOD_RECYCLE)
    }))
}

/// `ws new <name> --continue` / `--abandon` of an interrupted recycle.
pub fn resume(
    registry: &Registry,
    ident: &StoreIdentity,
    request: &NewRequest,
    abandon: bool,
    sudo_scan: bool,
) -> Result<RecycleReport, CheckpointError> {
    let barriers_from = SyncCounts::now();
    let mut report = resume_run(registry, ident, request, abandon, sudo_scan).map_err(|err| {
        let listed = registry.list().ok();
        let stopped = listed.and_then(|all| {
            let mut all = all.records.into_iter();
            all.find(|r| r.name == request.name && r.state == STATE_CREATING)
        });
        match stopped {
            Some(r) => crate::create::with_the_way_on(registry, &r.workspace_id, err),
            None => err,
        }
    })?;
    report.barriers = SyncCounts::now().since(barriers_from);
    Ok(report)
}

fn resume_run(
    registry: &Registry,
    ident: &StoreIdentity,
    request: &NewRequest,
    abandon: bool,
    sudo_scan: bool,
) -> Result<RecycleReport, CheckpointError> {
    let started = Instant::now();
    let find = |name: &str| -> Result<Record, CheckpointError> {
        registry
            .list()?
            .records
            .into_iter()
            .find(|r| {
                r.name == name
                    && r.state == STATE_CREATING
                    && r.create
                        .as_ref()
                        .is_some_and(|c| c.method == METHOD_RECYCLE)
            })
            .ok_or_else(|| {
                fail(
                    "ws/new-nothing-to-resume",
                    format!("no unfinished recycle into `{name}` is recorded"),
                )
            })
    };
    let new = find(&request.name)?;
    let from = new.recycled_from.clone().ok_or_else(|| {
        fail(
            "ws/recycle-record-damaged",
            "the new record names no recycled workspace",
        )
    })?;
    let _new_lock = registry.create_lock(&new.workspace_id)?;
    let _old_lock = registry.recycle_lock(&from.workspace_id)?;
    let _no_reclaim = registry.reclaim_lock(&from.workspace_id)?;
    // Read again under the locks.
    let new = find(&request.name)?;
    let listing = registry.list()?;
    let old = listing
        .records
        .iter()
        .find(|r| r.workspace_id == from.workspace_id)
        .cloned();
    let op = new
        .create
        .as_ref()
        .map(|c| c.op.clone())
        .unwrap_or_default();
    // Going on and undoing both take files out of the tree.
    registry.gate(&[&new.workspace_id, &from.workspace_id])?;
    let ours = |r: &Record| r.recycle.as_ref().is_some_and(|i| i.op == op);
    // Matched by the operation whatever its state now (a restore of a
    // recycled record may have made it ready again since).
    let Some(old) = old.filter(|r| ours(r)) else {
        // The intent never reached the old record: nothing was changed.
        registry.with_store_lock("ws-recycle", || registry.remove_locked(&new.workspace_id))?;
        return Ok(not_begun(registry.store(), new, from));
    };
    let info = old.recycle.clone().expect("checked above");
    // An abandon that stopped before it dropped the new record: the abandon
    // is finished (a tree let go of is never made ready). One that let go of a
    // half-recycled tree still has to lock it, and to tell what is left, unless
    // the tree is another workspace by now.
    let is_anothers = listing.records.iter().any(|r| {
        ![&new.workspace_id, &old.workspace_id].contains(&&r.workspace_id)
            && !crate::registry::is_history(&r.state)
            && checkpoint_fs::ntfs::same_path(Path::new(&r.path), Path::new(&old.path))
    });
    let letting_go = info.phase == RECYCLE_ABANDONED && old.state == STATE_RECYCLED && !is_anothers;
    let abandon = abandon || letting_go;
    if info.phase == RECYCLE_ABANDONED && !letting_go {
        registry.with_store_lock("ws-recycle", || registry.remove_locked(&new.workspace_id))?;
        let mut report = not_begun(registry.store(), new, from);
        report.notes = vec![format!(
            "the recycle into `{}` was abandoned by an earlier run; its record is dropped now. {}",
            request.name,
            info.note.clone().unwrap_or_default()
        )];
        return Ok(report);
    }
    if old.state != STATE_RECYCLING && info.phase != RECYCLE_DONE && !letting_go {
        return Err(fail(
            "ws/recycle-record-damaged",
            format!(
                "{} is {} but its recycle is in phase {}; nothing was changed",
                old.name, old.state, info.phase
            ),
        ));
    }
    let tree_path = PathBuf::from(&old.path);
    let store = registry.store().to_path_buf();
    let reader = StoreReader::new(&store);
    let checkout = checkout_manifest(
        &store,
        &info.checkpoint,
        info.umask.unwrap_or_else(crate::create::umask),
    )?;
    let commit = Oid::from_hex(info.commit.as_bytes()).ok_or_else(|| {
        fail(
            "ws/new-resume-unreadable",
            "the recorded commit is not an id",
        )
    })?;
    // The commit's tree as git has it; when the repository no longer has
    // the commit (collected since), the same rows from the imported
    // checkpoint, every blob id computed from the stored bytes.
    let from_repo = PlatformRootedDir::open(&request.project_root)
        .ok()
        // Read as the plan read it (`create::plan_source`), alternates
        // included, or a run begun in a `git clone --shared` could never
        // be continued.
        .and_then(|root| GitRepo::open_following_alternates(&root, crate::create::limits()).ok())
        .and_then(|repo| match import::read_tree(&repo, commit) {
            Ok(TreeVerdict::Ok(tree)) => Some(tree),
            _ => None,
        });
    let git_tree = match from_repo {
        Some(tree) => tree,
        // Its files could be rebuilt from the imported checkpoint, but git
        // cannot point a branch or HEAD at a commit it no longer has.
        None if !abandon => {
            return Err(fail(
                "ws/recycle-commit-gone",
                format!(
                    "commit {} is no longer in the repository (collected since the recycle \
                     began, or the repository cannot be read), so git cannot be switched to \
                     it. Fetch it again and {}, or {} (the previous agent's work stays \
                     restorable from its rescue)",
                    short(&info.commit),
                    advice::new_command(&store, &request.name, "--continue"),
                    advice::new_command(&store, &request.name, "--abandon")
                ),
            ))
        }
        // An abandon needs no tree of the commit: an empty one stands in.
        None => GitTree {
            commit,
            tree: commit,
            rows: Vec::new(),
            gitlinks: Vec::new(),
            gitlink_oids: Vec::new(),
            attributes: Vec::new(),
        },
    };
    // The policy the rescue was made under, read back from it and checked
    // against the record.
    let tip = info.rescue_tip().unwrap_or_default().to_string();
    let ignore = crate::saved::load_ignore(&reader, &tip).map_err(|why| {
        fail(
            "ws/rescue-unverified",
            format!("the policy the rescue was made under could not be read back: {why}"),
        )
    })?;
    if crate::saved::ignore_digest(&ignore) != info.ignore_digest {
        return Err(fail(
            "ws/cannot-tell",
            "the rescue's ignore policy is not the one the recycle recorded; nothing was changed",
        ));
    }
    let policy = ResolvedPolicy::read_back(ignore, old.policy_hash.clone());
    let mut run = Run {
        registry,
        ident: ident.clone(),
        store: store.clone(),
        project: request.project_root.clone(),
        old,
        new,
        tree_path,
        // The durability the recycle was started with, whatever this
        // resume's flags say (review round 4, finding 5b): the record's
        // no_sync is what the verify's hints and the report go by.
        durable: !info.no_sync,
        threads: request.threads,
        git_tree,
        checkout,
        policy,
        proof: None,
        judged: None,
        placed: HashMap::new(),
        time: None,
        counts: Counts {
            removed: info.removed,
            written: info.written,
            kept: info.kept,
            rehashed: 0,
            synced: 0,
        },
        timings: Vec::new(),
        notes: info.note.iter().cloned().collect(),
        sudo_scan,
    };
    if !abandon && info.no_sync != (request.durability != Durability::Durable) {
        run.notes.push(format!(
            "this recycle was started {}, and it finishes the same way (a resume does not \
             change it)",
            if info.no_sync {
                "with --no-sync"
            } else {
                "durable (without --no-sync)"
            }
        ));
    }
    if abandon {
        return abandon_run(run, from);
    }
    let git = if run.info().phase == RECYCLE_DONE {
        run.finish()?;
        run.ready();
        GitOutcome {
            kind: "attached",
            detail: "an earlier run switched git and recorded the old workspace".to_string(),
            commands: Vec::new(),
        }
    } else {
        run.drive(true)
            .map_err(|err| undo_if_untouched(&run, err))?
    };
    run.timings
        .push(("total", started.elapsed().as_millis() as u64));
    let carried = (0, Some(0), Vec::new());
    let tool_state = tool_state_notes(&run.tree_path);
    Ok(report(run, git, true, Vec::new(), carried, tool_state))
}

pub(super) fn not_begun(store: &Path, new: Record, from: RecycledFrom) -> RecycleReport {
    let mut record = new.clone();
    record.state = "abandoned".to_string();
    let again = new.name.clone();
    let old = Record {
        workspace_id: from.workspace_id.clone(),
        name: from.name.clone(),
        ..new
    };
    RecycleReport {
        record,
        old,
        commit: String::new(),
        branch: None,
        resumed: true,
        abandoned: true,
        removed: 0,
        written: 0,
        kept: 0,
        rehashed: 0,
        synced: 0,
        barriers: SyncCounts::default(),
        rescue: Vec::new(),
        carried: (0, Some(0), Vec::new()),
        considered: Vec::new(),
        git: GitOutcome {
            kind: "none",
            detail: "the recycle never began: nothing was changed".to_string(),
            commands: Vec::new(),
        },
        timings: Vec::new(),
        notes: vec![format!(
            "the recycle of {} never began (its old workspace was never marked): nothing was \
             changed; the new record was dropped. Run {} again",
            from.name,
            advice::new_command(store, &again, "--recycle")
        )],
        tool_state: Vec::new(),
    }
}

/// `--abandon`. Before the clearing: the old workspace is put back as it
/// was. After it: nothing more is removed or put back; the old record keeps
/// its rescue as `recycled`, the new one is dropped, the tree stays.
pub(super) fn abandon_run(
    mut run: Run<'_>,
    from: RecycledFrom,
) -> Result<RecycleReport, CheckpointError> {
    let phase = run
        .old
        .recycle
        .as_ref()
        .map(|i| i.phase.clone())
        .unwrap_or_default();
    let mut notes = Vec::new();
    if run.info().phase == RECYCLE_DONE {
        return Err(fail(
            "ws/recycle-abandon-done",
            format!(
                "the recycle into `{}` is finished but for its record; {} finishes it",
                run.new.name,
                run.command("--continue")
            ),
        ));
    }
    // A clearing that removed nothing yet is put back too: the same
    // walk-and-compare the proof made finds every path of the one rescue
    // still in the tree with its bytes, kind and mode. Files added since
    // are just extra (review round 4, finding 5c); a path removed or changed
    // is not told apart from the clearing's work, so that tree stays.
    let mut added = 0;
    let untouched = phase == RECYCLE_INTENT
        || (phase == RECYCLE_CLEARING && run.info().rescue_checkpoints.len() == 1 && {
            let tip = run.info().rescue_tip().unwrap_or_default().to_string();
            match crate::reclaim::check_tree(
                &run.store,
                &run.tree_path,
                &run.head(),
                None,
                &run.policy,
            )
            .map(|c| c.saved)
            {
                Ok(crate::saved::Saved::Saved { checkpoint, .. }) => checkpoint == tip,
                Ok(crate::saved::Saved::Unsaved(u)) => {
                    added = u.added;
                    u.checkpoint == tip && u.removed == 0 && u.modified == 0
                }
                _ => false,
            }
        });
    if untouched {
        notes.extend(let_go_untouched(&run)?);
        notes.push(format!(
            "abandoned before the tree was changed: {} is a released workspace again, its tree \
             as it was{}; the rescue saved first stays on its head",
            from.name,
            if added > 0 {
                format!(
                    " ({added} path(s) added since are not in that rescue; a later reclaim or \
                     recycle saves the tree again before it removes anything)"
                )
            } else {
                String::new()
            }
        ));
    } else {
        let staging_kept = if phase == RECYCLE_CLEARING {
            run.staging_that_stays()
        } else {
            let there = !staging::gone(Path::new(&run.info().staging));
            there.then(|| run.staging_left_note())
        };
        // The tree is let go of as it stands: its marker (the old
        // workspace's, unless the run got that far) is removed only when it is
        // still one of this operation's, judged on the very entry unlinked.
        let marker_removed = remove_marker_if_ours(&run);
        if phase != RECYCLE_ABANDONED {
            run.let_go_of_the_tree()?;
        }
        // Locked, so a plain `git worktree remove` (or `prune`) never takes
        // it, and what it holds, before the owner has looked. Before the new
        // record goes: without that no later run could do it. (A later run
        // locks only the tree that the recycle began on.)
        if phase != RECYCLE_ABANDONED || run.open_tree().is_ok() {
            let common = Path::new(&run.info().common_dir);
            let tree = run.tree_path.to_string_lossy();
            let lock = ["worktree", "lock", "--reason", ABANDON_LOCK, &tree];
            let _ = run_writing(common, &lock);
        }
        run.registry.with_store_lock("ws-recycle", || {
            run.registry.remove_locked(&run.new.workspace_id)
        })?;
        notes.push(format!(
            "abandoned after the clearing of {} had begun (files may have been removed): nothing more \
             was removed or put back. \
             The tree is left as it stands and is no longer a registered workspace{}; git still \
             has it registered as a worktree (how to drop it safely is below). The \
             previous agent's work is in its rescue: {}{}",
            run.tree_path.display(),
            if marker_removed {
                " (ckpt's marker was removed)"
            } else {
                ""
            },
            advice::restore_elsewhere(&run.store, &from.workspace_id),
            staging_kept
                .map(|said| format!("; {said}"))
                .unwrap_or_default()
        ));
        if let Some(said) = git_left(&run) {
            notes.push(said);
        }
    }
    let mut record = run.new.clone();
    record.state = "abandoned".to_string();
    let rescue = run
        .old
        .recycle
        .as_ref()
        .map(|i| i.rescue_checkpoints.clone())
        .unwrap_or_default();
    Ok(RecycleReport {
        record,
        old: run.old.clone(),
        commit: run.info().commit.clone(),
        branch: run.info().branch.clone(),
        resumed: true,
        abandoned: true,
        removed: run.counts.removed,
        written: run.counts.written,
        kept: 0,
        rehashed: 0,
        synced: 0,
        barriers: SyncCounts::default(),
        rescue,
        carried: (0, Some(0), Vec::new()),
        considered: Vec::new(),
        git: GitOutcome {
            kind: "none",
            detail: "git was left as it is".to_string(),
            commands: Vec::new(),
        },
        timings: Vec::new(),
        notes,
        tool_state: Vec::new(),
    })
}

impl Run<'_> {
    /// The old record keeps its rescue as `recycled`; nothing is registered at
    /// the tree any more.
    fn let_go_of_the_tree(&mut self) -> Result<(), CheckpointError> {
        let head = self.head();
        let id = self.old.workspace_id.clone();
        self.registry.with_store_lock("ws-recycle", || {
            let publisher = Publisher::open(&self.store)?;
            HeadStore::new(&publisher).stamp_workspace_rescue(&head, &id)?;
            Ok(())
        })?;
        let now = now_iso();
        let store = self.store.clone();
        let tree = self.tree_path.display().to_string();
        self.update_old(|r| {
            let info = r.recycle.as_mut().expect("checked");
            info.phase = RECYCLE_ABANDONED.to_string();
            info.finished_at = Some(now.clone());
            info.add_note(&format!(
                "abandoned part way: the tree at {tree} was left as it stood, unregistered"
            ));
            r.reclaim = Some(reclaim_info(info, &store, &now, &r.path));
            r.rescue_head = Some(head.clone());
            r.state = STATE_RECYCLED.to_string();
            r.session = None;
            Ok(())
        })
    }
}

/// What an abandon after the clearing leaves of git, in words, with the
/// commands that remove it: the branch this recycle made (it is never
/// deleted for you) and where the tree's HEAD and index stand. Git is left
/// exactly as the stopped run left it (each step is whole on its own: the
/// branch made, HEAD moved, the index replaced, in that order).
/// The reason an abandoned recycle locks the tree's registration with.
const ABANDON_LOCK: &str =
    "ckpt: an abandoned recycle left this tree; it may hold the only copy of work";

/// What unlocks the registration `admin` and has Git drop the worktree `tree`.
/// PowerShell 5.1 has no `&&`.
fn drop_worktree(admin: &Path, common: &str, tree: &Path) -> String {
    let unlock = crate::restore::git::unlock_command(admin);
    let remove = format!(
        "git -C {} worktree remove {}",
        advice::quoted(common),
        advice::quoted(&tree.to_string_lossy())
    );
    if cfg!(windows) {
        format!("{}, then {}", advice::code(&unlock), advice::code(&remove))
    } else {
        format!("`{unlock} && {remove}`")
    }
}

pub(super) fn git_left(run: &Run<'_>) -> Option<String> {
    let info = run.info();
    let tree = &run.tree_path;
    let common = Path::new(&info.common_dir);
    let symbolic = git_run(tree, &["symbolic-ref", "-q", "HEAD"])
        .map(crate::create::git_text)
        .ok();
    let head_now = git_run(tree, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .map(crate::create::git_text)
        .ok();
    let mut out = Vec::new();
    if let (Some(branch), Some(_)) = (&info.branch, &info.git_step) {
        let full = format!("refs/heads/{branch}");
        if let Ok(tip) = git_run(common, &["rev-parse", "--verify", "--quiet", &full]) {
            let tip = crate::create::git_text(tip);
            let elsewhere = checked_out_elsewhere(common, &full, tree);
            if tip == info.commit && elsewhere.is_none() {
                // Described, never a deletion command: a branch is the
                // owner's to keep or drop (no `update-ref -d` is printed).
                out.push(format!(
                    "the recycle made branch {branch} at {}, and it is still there with nothing \
                     on it but that commit: it is yours to keep or delete",
                    short(&info.commit)
                ));
            } else {
                out.push(format!(
                    "branch {branch} (made by this recycle at {}) is now at {}{}: it holds work \
                     made since; it is yours, keep it",
                    short(&info.commit),
                    short(&tip),
                    elsewhere
                        .map(|w| format!(" and is checked out in {w}"))
                        .unwrap_or_default()
                ));
            }
        }
    }
    // Commits only the tree's detached HEAD holds: removing the worktree
    // would leave them on no ref (review round 3, finding 3).
    let mut first_steps: Vec<String> = Vec::new();
    if let crate::reclaim::VcsReclaim::Git(facts) = crate::reclaim::vcs::probe_last_look(tree) {
        if facts.detached && facts.unheld_head > 0 {
            let at = head_now.clone().unwrap_or_default();
            out.push(format!(
                "HEAD is detached at {} with {} commit(s) that no branch, tag or remote holds",
                short(&at),
                facts.unheld_head
            ));
            first_steps.push(format!(
                "keep them on a branch: {}",
                branch_command(tree, &at)
            ));
        }
    }
    // So with what a ref of this worktree alone names, and what else a new
    // worktree does not have.
    if let Some(admin) = registration_of(&tree.join(".git"), common) {
        let refused = match look_at_worktree_state(tree, &admin, "go on") {
            Ok((_, refused)) => refused,
            Err(err) => vec![err],
        };
        first_steps.extend(refused.into_iter().map(|err| err.message));
    }
    // Git-ignored files `git worktree remove` would delete without a word,
    // beyond the carried build output (review round 3, finding 4).
    let ignored: Vec<String> = git_run(
        tree,
        &[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
    )
    .map(crate::create::git_text)
    .unwrap_or_default()
    .lines()
    .map(|l| l.trim_end_matches('/').to_string())
    .filter(|l| !l.is_empty() && !checkpoint_capture::ignore::is_ignored(l, &run.policy.ignore))
    .collect();
    if !ignored.is_empty() {
        first_steps.push(format!(
            "copy out the git-ignored files that are not build output, which nothing else \
             holds: {}",
            ignored.join(", ")
        ));
    }
    let old = info.git.as_ref();
    let moved = head_now.as_deref() != old.and_then(|g| g.head.as_deref())
        || symbolic.as_deref()
            != old
                .and_then(|g| g.branch.as_deref())
                .map(|b| format!("refs/heads/{b}"))
                .as_deref();
    {
        out.push(format!(
            "the tree's HEAD is {} ({}); its index is {}",
            symbolic.as_deref().unwrap_or("detached"),
            head_now.as_deref().map_or("?", short),
            if moved {
                "the one this recycle wrote, or the old one if it stopped before writing it"
            } else {
                "the old one"
            }
        ));
        let mut steps = first_steps;
        // The deliberate removal is named only for the recycle's own tree
        // while its registration carries the lock ckpt just put on it, and
        // that lock comes off by its admin directory, never by path
        // (review round 9). Otherwise the state is described and nothing
        // is named.
        let ours =
            crate::restore::git::registration_of(&tree.join(".git"), Path::new(&info.common_dir))
                .filter(|admin| crate::restore::git::locked_with(admin, ABANDON_LOCK));
        match ours {
            Some(admin) => steps.push(format!(
                "ckpt locked the worktree so nothing removes it by accident; when what you want \
                 is out of it: {}. That deletes every \
                 git-ignored file in the tree (the carried build output and anything else git \
                 ignores) without asking; git refuses only for changes and untracked files, \
                 and `--force` deletes those too",
                drop_worktree(&admin, &info.common_dir, tree)
            )),
            None => steps.push(
                "ckpt could not lock the worktree (it may be locked already, by you or by git), \
                 so it names no command to remove it: the tree and its registration are yours \
                 to keep or remove"
                    .to_string(),
            ),
        }
        out.push(format!("to drop them: {}", steps.join(", ")));
    }
    Some(format!("git: {}", out.join("; ")))
}

/// Remove the tree's marker when it is the old workspace's or this
/// operation's new one, judged on the open handle of the entry unlinked.
pub(super) fn remove_marker_if_ours(run: &Run<'_>) -> bool {
    let Ok(tree) = PlatformRootedDir::open(&run.tree_path) else {
        return false;
    };
    let old = (run.old.workspace_id.clone(), run.old.marker_nonce.clone());
    let new = (
        run.new.workspace_id.clone(),
        run.info().marker_nonce.clone(),
    );
    let guard = |existing: checkpoint_fs::Existing<'_>| -> Result<(), CheckpointError> {
        use std::io::Read as _;
        let not_ours = || fail("ws/recycle-marker-not-ours", "the marker is not this run's");
        match existing {
            checkpoint_fs::Existing::File(file) => {
                let mut bytes = Vec::new();
                file.take(16 * 1024)
                    .read_to_end(&mut bytes)
                    .map_err(|_| not_ours())?;
                match crate::registry::Marker::parse(&bytes) {
                    Some(m)
                        if (m.workspace_id == old.0 && m.marker_nonce == old.1)
                            || (m.workspace_id == new.0 && m.marker_nonce == new.1) =>
                    {
                        Ok(())
                    }
                    _ => Err(not_ours()),
                }
            }
            _ => Err(not_ours()),
        }
    };
    let removed = remove_guarded(&tree, MARKER_FILE, &guard).is_ok();
    removed && !matches!(tree.metadata(MARKER_FILE), Ok(Some(_)))
}
