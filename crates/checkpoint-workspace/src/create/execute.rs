//! Running a plan: the intent record, the source checkpoint, `--abandon`.

use super::*;

/// Run a planned `ws new`. See the module docs.
pub fn execute(registry: &Registry, mut plan: NewPlan) -> Result<NewReport, CheckpointError> {
    let started = Instant::now();
    // One run per interrupted workspace: the lock first, then the record
    // as it is now (another run may have finished or abandoned it).
    let mut _held = None;
    if let Some(stale) = plan.resume.clone() {
        _held = Some(registry.create_lock(&stale.workspace_id)?);
        let now = registry
            .list()?
            .records
            .into_iter()
            .find(|r| r.workspace_id == stale.workspace_id)
            .filter(|r| {
                r.state == STATE_CREATING
                    && r.create.as_ref().map(|c| &c.op) == stale.create.as_ref().map(|c| &c.op)
            })
            .ok_or_else(|| {
                fail(
                    "ws/busy",
                    format!(
                        "the unfinished `ws new {}` changed while this run started (another run \
                         finished or abandoned it); look with `ckpt ws list`",
                        stale.name
                    ),
                )
            })?;
        plan.resume = Some(now);
    }
    if plan.request.resume == Resume::Abandon {
        return abandon(registry, plan);
    }
    let resumed = plan.resume.is_some();
    let mut timings: Vec<(&'static str, u64)> = std::iter::once(("plan", plan.plan_ms))
        .chain(plan.plan_steps.iter().copied())
        .collect();
    let mut notes = plan.notes.clone();
    // The fast path's checkpoint comes first: the record names it, and an
    // import touches nothing outside the store.
    let mut source = None;
    if plan.method == Method::Fast && !resumed {
        let t = Instant::now();
        match source_for(&mut plan) {
            Ok(found) => source = Some(found),
            // Nothing outside the store was touched yet: a tree the reader
            // could list but not read (a blob over the size cap, a link
            // target that is not text, ...) is git's to check out.
            Err(err) if err.code == "ws/new-import-failed" => {
                let reason = format!("the import failed ({})", err.message);
                notes.push(format!("{reason}; git does the checkout"));
                plan.method = Method::Git { reason };
            }
            Err(err) => return Err(err),
        }
        timings.push(("import", t.elapsed().as_millis() as u64));
    }
    let record = match &plan.resume {
        Some(record) => record.clone(),
        None => new_record(
            &plan,
            match &source {
                Some(Source::Cached(id, _)) => Some(id.as_str()),
                _ => None,
            },
        )?,
    };
    // A fresh run holds its own workspace's lock from before its intent is
    // written: an `--abandon` or `--continue` of the name meanwhile is busy.
    if _held.is_none() {
        _held = Some(registry.create_lock(&record.workspace_id)?);
    }
    let mut run = Run {
        registry,
        timings,
        notes,
        plan,
        record,
    };
    let mut report = match run.plan.method.clone() {
        Method::Fast => fast(&mut run, resumed, source),
        Method::Git { reason } => {
            if !resumed {
                let t = Instant::now();
                registry.begin_create(&run.record)?;
                run.timings.push(("intent", t.elapsed().as_millis() as u64));
                crash_point("ws-new:intent-recorded");
            }
            slow(&mut run, &reason, resumed)
        }
    }?;
    report.timings.push((
        "total",
        started.elapsed().as_millis() as u64 + run.plan.plan_ms,
    ));
    Ok(report)
}

/// The checkpoint holding the plan's tree: the cached one, or a fresh
/// import. `.2`: imported by this call.
pub(crate) fn checkpoint_for(
    plan: &mut NewPlan,
    notes: &mut Vec<String>,
) -> Result<(String, TreeManifest, bool), CheckpointError> {
    if let Some((id, manifest)) = plan.cached.take() {
        return Ok((id, manifest, false));
    }
    let tree = plan.tree.as_ref().expect("a fast plan has its tree");
    let (done, manifest) = import::import(
        &plan.request.store,
        plan.request.project_id.as_deref().unwrap_or(""),
        plan.request.root_id.as_deref().unwrap_or(""),
        &plan.request.project_root,
        tree,
    )?;
    notes.push(import_note(tree, &done));
    Ok((done.checkpoint, manifest, true))
}

/// What the record writer of a fresh fast run did: the record as written
/// (with its checkpoint), and the import it published, if any.
pub(super) type IntentDone = Result<(Record, Option<import::Imported>), CheckpointError>;

/// Where a fresh fast run's files come from.
pub(super) enum Source {
    /// A checkpoint already holding the tree.
    Cached(String, TreeManifest),
    /// An import whose objects are stored and whose record is not written
    /// yet (it is written with the intent, in one store lock).
    Prepared(Box<import::Prepared>),
}

pub(super) fn source_for(plan: &mut NewPlan) -> Result<Source, CheckpointError> {
    if let Some((id, manifest)) = plan.cached.take() {
        return Ok(Source::Cached(id, manifest));
    }
    let tree = plan.tree.as_ref().expect("a fast plan has its tree");
    Ok(Source::Prepared(Box::new(import::import_blobs(
        &plan.request.store,
        plan.request.root_id.as_deref().unwrap_or(""),
        &plan.request.project_root,
        tree,
    )?)))
}

pub(crate) fn import_note(tree: &GitTree, done: &import::Imported) -> String {
    format!(
        "imported tree {} into the store: {} file(s), {} byte(s) in {} ms",
        short(&tree.tree.to_hex()),
        done.files + done.links,
        done.bytes,
        done.elapsed_ms
    )
}

/// The `creating` record this run will write (not written here).
pub(super) fn new_record(
    plan: &NewPlan,
    checkpoint: Option<&str>,
) -> Result<Record, CheckpointError> {
    let id = format!("ws-{}", new_hex(8)?);
    let op = new_hex(4)?;
    let nonce = new_hex(16)?;
    let parent = plan.target.parent().unwrap_or(&plan.target);
    let fast = plan.method == Method::Fast;
    let staging = fast.then(|| {
        parent
            .join(format!("{STAGING_PREFIX}{id}-{op}"))
            .to_string_lossy()
            .into_owned()
    });
    let git_temp = fast.then(|| {
        parent
            .join(format!("{STAGING_PREFIX}{id}-{op}-git"))
            .to_string_lossy()
            .into_owned()
    });
    let now = now_iso();
    Ok(Record {
        workspace_id: id,
        name: plan.request.name.clone(),
        path: plan.target.to_string_lossy().into_owned(),
        project_id: plan.request.project_id.clone(),
        base_checkpoint: checkpoint.map(str::to_string),
        base_vcs_rev: Some(plan.commit.clone()),
        policy_hash: None,
        backend: BACKEND_CREATED.to_string(),
        state: STATE_CREATING.to_string(),
        created_at: now.clone(),
        last_seen_at: now.clone(),
        rescue_head: None,
        released_at: None,
        session: None,
        marker_nonce: nonce.clone(),
        reclaim: None,
        restore: None,
        recycle: None,
        recycled_from: None,
        create: Some(CreateInfo {
            op,
            phase: CREATE_INTENT.to_string(),
            method: plan.method.word().to_string(),
            rev: plan.rev.clone(),
            commit: plan.commit.clone(),
            branch: plan.branch.clone(),
            new_branch: plan.new_branch,
            common_dir: plan.common_dir.to_string_lossy().into_owned(),
            checkpoint: checkpoint.map(str::to_string),
            staging,
            git_temp,
            marker_nonce: nonce,
            started_at: now,
            finished_at: None,
        }),
    })
}

/// `--abandon`: undo an interrupted `ws new`. Before placement its staging
/// goes; after it the tree stays, every file of it (H148).
pub(super) fn abandon(registry: &Registry, plan: NewPlan) -> Result<NewReport, CheckpointError> {
    let record = plan.resume.clone().expect("abandon plans carry the record");
    let run = Run {
        registry,
        timings: Vec::new(),
        notes: Vec::new(),
        plan,
        record,
    };
    let mut notes = Vec::new();
    let create = run.create().clone();
    // A placement an earlier run began is finished first (its tree is
    // never treated as staging).
    if let Some(note) = run.recover_placing()? {
        notes.push(note);
    }
    // What git holds is asked whatever the tree looks like now (its marker
    // may be gone: `git clean -fdx`). A registration this run provably made,
    // at the planned ref and commit, keeps the record, for --continue
    // (H148). Anything else git holds is let go of: the tree, its branch and
    // its commits are kept as they are, and nothing says to reclaim or
    // finish a tree this run cannot prove is its own (review round 6,
    // findings 2 and 3).
    let holds = git_holds(&run);
    let target_exists = std::fs::symlink_metadata(&run.plan.target).is_ok();
    let mut why_not_ours = None;
    if holds.has_it() && create.method == "fast" {
        match fast_ownership(&run, &holds) {
            Owned::Proven => {
                return Err(fail(
                    "ws/new-abandon-placed",
                    format!(
                        "{} is kept and nothing was removed:{} It is the worktree this run \
                         made, so finish it with `ckpt ws new {} --continue`, then `ckpt ws \
                         reclaim {} --yes` if it is not wanted",
                        run.plan.target.display(),
                        holds.told(&run),
                        run.record.name,
                        run.record.name
                    ),
                ));
            }
            Owned::NotOurs(why) => why_not_ours = Some(why),
        }
    }
    // ckpt's own lock goes whatever git's version; the note says so, or
    // gives the command when it could not (finding 7b).
    let lock_note = release_lock(&run);
    // A placed tree is never deleted: it is let go of, every file kept where
    // it is (its marker removed when it is still this run's).
    let placed = run.placed();
    if placed {
        notes.push(release_placed(&run, &holds, None));
    } else if target_exists {
        notes.push(format!(
            "{} exists and is kept as it is (it holds no marker of this run, so it may be this \
             workspace's tree with its marker removed, or something else); nothing in it was \
             touched and it is not a registered workspace. {UNSAVED_TREE}{}",
            run.plan.target.display(),
            holds.told(&run)
        ));
    } else if holds.branch_left.is_some() || holds.scratch {
        notes.push(holds.told(&run).trim().to_string());
    }
    if let Some(why) = why_not_ours {
        notes.push(format!(
            "{why}; it is let go of as it is: no file, branch or commit of it was touched"
        ));
    }
    notes.extend(lock_note);
    // After placement the container is empty (the rename took its tree):
    // at most an `rmdir`. Before it, what the container holds was never
    // public and goes with the record.
    let removed = if placed || create.phase != CREATE_INTENT {
        if let (Some(name), Ok(parent)) = (
            run.staging_name(),
            PlatformRootedDir::open(&run.parent_path()),
        ) {
            let _ = parent.remove_empty_dir(&name);
        }
        false
    } else {
        run.remove_staging()?
    };
    registry.discard_create(&run.record.workspace_id, &create.op)?;
    if removed {
        notes.push("removed the staging directory the interrupted run left".to_string());
    }
    let mut record = run.record.clone();
    record.state = "abandoned".to_string();
    Ok(NewReport {
        record,
        method: run.plan.method.clone(),
        commit: create.commit.clone(),
        branch: create.branch.clone(),
        checkpoint: create.checkpoint.clone(),
        imported: false,
        files: 0,
        links: 0,
        bytes: 0,
        synced: false,
        resumed: true,
        git: GitOutcome {
            kind: "none",
            detail: if holds.has_it() {
                "what git holds of the tree is kept as it is; ckpt no longer records it".to_string()
            } else {
                "git holds nothing of this workspace's tree".to_string()
            },
            commands: Vec::new(),
        },
        index_prepared: false,
        timings: Vec::new(),
        notes,
    })
}
