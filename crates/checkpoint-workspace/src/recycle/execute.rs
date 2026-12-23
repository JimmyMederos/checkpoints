//! Starting a recycle: begin, execute, and the report.

use super::*;
use checkpoint_fs::ntfs::same_path;

/// Run a planned recycle. See the module docs.
pub fn execute(
    registry: &Registry,
    ident: &StoreIdentity,
    plan: RecyclePlan,
) -> Result<RecycleReport, CheckpointError> {
    execute_or_stop(registry, ident, plan).map_err(|stopped| stopped.error)
}

/// Why a recycle did not finish, and whether it left everything as it was.
#[derive(Debug)]
pub struct Stopped {
    pub error: CheckpointError,
    /// Nothing of the tree was changed and no record of this run is left:
    /// the old workspace is the released one it was and the new name is
    /// free. Decided by this run while it held both workspaces' locks
    /// (nothing recorded yet, or the records put back under the store lock),
    /// never by a later look. `false`: an interrupted recycle stays for
    /// `--continue` or `--abandon`.
    pub untouched: bool,
}

/// [`execute`], saying whether a failure left everything as it was.
pub fn execute_or_stop(
    registry: &Registry,
    ident: &StoreIdentity,
    plan: RecyclePlan,
) -> Result<RecycleReport, Stopped> {
    let recorded = std::cell::Cell::new(false);
    execute_inner(registry, ident, plan, &recorded).map_err(|error| Stopped {
        error,
        untouched: !recorded.get(),
    })
}

fn execute_inner(
    registry: &Registry,
    ident: &StoreIdentity,
    plan: RecyclePlan,
    recorded: &std::cell::Cell<bool>,
) -> Result<RecycleReport, CheckpointError> {
    // `total` is the whole run, planning included.
    let started = plan.started;
    let barriers_from = plan.barriers_from;
    let mut timings: Vec<(&'static str, u64)> = vec![("plan", plan.source.plan_ms)];
    timings.extend(plan.steps.iter().copied());
    let _old_lock = registry.recycle_lock(&plan.old.workspace_id)?;
    let _no_reclaim = registry.reclaim_lock(&plan.old.workspace_id)?;
    registry.gate(&[&plan.old.workspace_id])?;
    // A lock the old workspace's own run left (stopped between its ready
    // record and its unlock) goes before the recycle acts (review round 9).
    crate::restore::git::clear_own_ready_lock(&plan.old).map_err(|why| {
        fail(
            "ws/worktree-locked",
            format!(
                "the lock that a stopped run of ckpt left on the git worktree {} could not be \
                 removed ({why}); nothing was changed",
                plan.old.path
            ),
        )
    })?;
    let (new, mut info) = new_records(&plan)?;
    let _new_lock = registry.create_lock(&new.workspace_id)?;
    // 0. The new commit's checkpoint (an import touches only the store).
    let t = Instant::now();
    let mut source = plan.source;
    let mut notes = plan.notes.clone();
    let (checkpoint, _, _) = crate::create::checkpoint_for(&mut source, &mut notes)?;
    timings.push(("import", ms(t)));
    info.checkpoint = checkpoint.clone();
    let git_tree = source.tree.clone().expect("a recyclable plan has its tree");
    let store = registry.store().to_path_buf();
    // The modes a checkout gives under this umask, recorded: a resumed run
    // in another shell judges the tree by the same ones.
    info.umask = Some(crate::create::umask());
    let checkout = checkout_manifest(&store, &checkpoint, info.umask.unwrap_or(0o022))?;
    // 1. The tree, as the plan judged it.
    let tree_path = plan.tree.clone();
    let canonical = crate::registry::canonical_tree(&tree_path)?;
    if canonical != tree_path {
        return Err(fail(
            "ws/path-moved",
            format!(
                "{} now resolves to {}",
                tree_path.display(),
                canonical.display()
            ),
        ));
    }
    let tree = PlatformRootedDir::open(&canonical)?;
    if !crate::reclaim::marker_agrees(&tree, &plan.old) {
        return Err(fail(
            "ws/marker-mismatch",
            format!(
                "the marker in {} does not name {}",
                plan.old.path, plan.old.name
            ),
        ));
    }
    let policy = crate::policy::resolve_in(&tree, &canonical, &store)?;
    if !plan.policy.same_as(&policy) {
        return Err(fail(
            "ws/policy-changed",
            format!(
                "the ignore policy changed after the plan was made ({}); nothing was written",
                policy.describe()
            ),
        ));
    }
    info.dir_identity = crate::reclaim::identity_text(tree.identity());
    info.parent_identity = canonical.parent().and_then(crate::restore::dir_identity);
    info.ignore_digest = crate::saved::ignore_digest(&policy.ignore);
    drop(tree);
    let mut run = Run {
        registry,
        ident: ident.clone(),
        store: store.clone(),
        project: source.request.project_root.clone(),
        old: plan.old.clone(),
        new: new.clone(),
        tree_path: canonical,
        durable: source.request.durability == Durability::Durable,
        threads: source.request.threads,
        git_tree,
        checkout,
        policy,
        proof: None,
        judged: None,
        placed: HashMap::new(),
        time: None,
        counts: Counts::default(),
        timings,
        notes,
        sudo_scan: plan.sudo_scan,
    };
    // 2. Save and prove (the store only).
    let t = Instant::now();
    run.old.recycle = Some(info.clone());
    run.prove_whole()?;
    run.timings.push(("rescue", ms(t)));
    let tip = run.proof.as_ref().expect("proven").tip.clone();
    info.rescue_checkpoints = vec![tip.clone()];
    let totals = crate::reclaim::totals_of(&run.proof.as_ref().expect("proven").manifest);
    info.saved_files = totals.0;
    info.saved_bytes = totals.1;
    // The layout is judged on the proof before anything is recorded.
    run.judged = Some(run.diff()?);
    checkpoint_store::seam::pause_point("ws-recycle:proven-before-intent");
    // 3. Intent: both records, under one store lock.
    let t = Instant::now();
    let (old, new) = begin(registry, &plan.old, &new, &info, recorded)?;
    run.old = old;
    run.new = new;
    run.timings.push(("intent", ms(t)));
    crash_point("ws-recycle:intent-recorded");
    let git = match run.drive(false) {
        Ok(git) => git,
        Err(err) => {
            let (err, put_back) = undo_if_untouched_told(&run, err);
            if put_back {
                recorded.set(false);
            }
            return Err(crate::create::with_the_way_on(
                registry,
                &run.new.workspace_id,
                err,
            ));
        }
    };
    run.timings.push(("total", ms(started)));
    let mut report = report(
        run,
        git,
        false,
        plan.considered,
        plan.carried,
        plan.tool_state,
    );
    report.barriers = SyncCounts::now().since(barriers_from);
    Ok(report)
}

/// A failure before the clearing began leaves the tree as it was: the old
/// workspace goes back to `ready` (released), the new record and the
/// staging go. After it, the record stays for `--continue` / `--abandon`.
pub(super) fn undo_if_untouched(run: &Run<'_>, err: CheckpointError) -> CheckpointError {
    undo_if_untouched_told(run, err).0
}

/// [`undo_if_untouched`], and whether the records were put back.
fn undo_if_untouched_told(run: &Run<'_>, err: CheckpointError) -> (CheckpointError, bool) {
    let current = run.registry.list().ok().and_then(|l| {
        l.records
            .into_iter()
            .find(|r| r.workspace_id == run.old.workspace_id)
    });
    let untouched = current.as_ref().is_some_and(|r| {
        r.state == STATE_RECYCLING
            && r.recycle.as_ref().is_some_and(|i| {
                i.phase == RECYCLE_INTENT && Some(&i.op) == run.old.recycle.as_ref().map(|o| &o.op)
            })
    });
    if !untouched {
        return (err, false);
    }
    match let_go_untouched(run) {
        Ok(left) => (
            refusal(
                err.code,
                format!(
                    "{}; the tree was not changed and {} is a released workspace again{}",
                    err.message,
                    run.old.name,
                    // (Not twice, if it is what stopped the run.)
                    left.filter(|left| !err.message.starts_with(left.as_str()))
                        .map(|left| format!(". {left}"))
                        .unwrap_or_default()
                ),
                err.detail.clone(),
            ),
            true,
        ),
        Err(also) => (
            refusal(
                err.code,
                format!(
                    "{}; the tree was not changed, but the records could not be put back ({}): {}",
                    err.message,
                    also.message,
                    run.command("--abandon")
                ),
                err.detail.clone(),
            ),
            false,
        ),
    }
}

/// Put an untouched tree's records back: staging removed, the old record
/// `ready` (still released), the new one dropped. A staging directory that
/// cannot be removed, or that holds what ckpt did not put there, stays, and what
/// is said of it comes back: no later run could remove it either.
pub(super) fn let_go_untouched(run: &Run<'_>) -> Result<Option<String>, CheckpointError> {
    let left = run.staging_that_stays();
    let op = run.info().op.clone();
    run.registry.with_store_lock("ws-recycle", || {
        let listing = run.registry.list()?;
        if let Some(mut old) = listing
            .records
            .iter()
            .find(|r| r.workspace_id == run.old.workspace_id)
            .cloned()
        {
            run.registry.settle_owner(&mut old)?;
            if old.state == STATE_RECYCLING && old.recycle.as_ref().map(|i| &i.op) == Some(&op) {
                old.state = STATE_READY.to_string();
                if let Some(info) = old.recycle.as_mut() {
                    info.phase = RECYCLE_ABANDONED.to_string();
                    info.finished_at = Some(now_iso());
                }
                run.registry.write_locked(&old)?;
            }
        }
        if listing.records.iter().any(|r| {
            r.workspace_id == run.new.workspace_id
                && r.state == STATE_CREATING
                && r.create.as_ref().map(|c| &c.op) == Some(&op)
        }) {
            run.registry.remove_locked(&run.new.workspace_id)?;
        }
        Ok(())
    })?;
    Ok(left)
}

/// Write the two records of the intent, under one store lock: the new name
/// must be free, the old workspace still the released ready one the plan
/// judged (same nonce), and no other live record may claim its path.
pub(super) fn begin(
    registry: &Registry,
    old: &Record,
    new: &Record,
    info: &RecycleInfo,
    recorded: &std::cell::Cell<bool>,
) -> Result<(Record, Record), CheckpointError> {
    registry.with_store_lock("ws-recycle", || {
        let listing = registry.list()?;
        if let Some(other) = listing
            .records
            .iter()
            .find(|r| r.name == new.name && !crate::registry::is_history(&r.state))
        {
            return Err(fail(
                "ws/name-taken",
                format!(
                    "a workspace named `{}` is already registered ({}, {})",
                    new.name, other.workspace_id, other.state
                ),
            ));
        }
        let Some(mut now) = listing
            .records
            .iter()
            .find(|r| r.workspace_id == old.workspace_id)
            .cloned()
        else {
            return Err(fail(
                "ws/busy",
                format!("{} is no longer registered", old.name),
            ));
        };
        if now.state != STATE_READY
            || now.released_at.is_none()
            || now.marker_nonce != old.marker_nonce
            // The same release and the same session (unit and all) the plan
            // judged: a new `ws run` that began meanwhile is in use.
            || now.released_at != old.released_at
            || now.session != old.session
        {
            return Err(fail(
                "ws/busy",
                format!(
                    "{} changed after the recycle looked at it (it is {}{}); nothing was \
                     changed. Run it again",
                    old.name,
                    now.state,
                    if now.released_at.is_none() {
                        ", not released"
                    } else {
                        ""
                    }
                ),
            ));
        }
        // A `ws save` can have come since the proof, and what it read can be older.
        // From this record on there is none any more.
        let head = crate::reclaim::head_name(&old.workspace_id);
        if crate::reclaim::tip_of(registry.store(), head)?.as_deref() != info.rescue_tip() {
            return Err(fail(
                "ws/busy",
                format!(
                    "{} was saved after the recycle looked at it; nothing was changed. Run it \
                     again",
                    old.name
                ),
            ));
        }
        if let Some(other) = listing.records.iter().find(|r| {
            r.workspace_id != old.workspace_id
                && !crate::registry::is_history(&r.state)
                && (same_path(Path::new(&r.path), Path::new(&old.path))
                    || r.restore.as_ref().is_some_and(|op| {
                        op.in_progress() && same_path(Path::new(&op.target), Path::new(&old.path))
                    }))
        }) {
            return Err(fail(
                "ws/new-path-claimed",
                format!(
                    "{} is also claimed by workspace `{}` ({})",
                    old.path, other.name, other.state
                ),
            ));
        }
        registry.refuse_unless_ours(&now)?;
        registry.settle_owner(&mut now)?;
        now.state = STATE_RECYCLING.to_string();
        now.recycle = Some(info.clone());
        now.last_seen_at = now_iso();
        let mut new = new.clone();
        if let Some(c) = new.create.as_mut() {
            c.checkpoint = Some(info.checkpoint.clone());
        }
        new.base_checkpoint = Some(info.checkpoint.clone());
        // The new record first: a crash between the two leaves a `creating`
        // record whose old workspace is untouched, which `--continue` and
        // `--abandon` both drop.
        recorded.set(true);
        registry.write_locked(&new)?;
        registry.write_locked(&now)?;
        Ok((now, new))
    })
}

pub(super) fn report(
    run: Run<'_>,
    git: GitOutcome,
    resumed: bool,
    considered: Vec<Considered>,
    carried: (u64, Option<u64>, Vec<String>),
    tool_state: Vec<String>,
) -> RecycleReport {
    let info = run.old.recycle.clone();
    RecycleReport {
        commit: info.as_ref().map(|i| i.commit.clone()).unwrap_or_default(),
        branch: info.as_ref().and_then(|i| i.branch.clone()),
        rescue: info
            .as_ref()
            .map(|i| i.rescue_checkpoints.clone())
            .unwrap_or_default(),
        record: run.new,
        old: run.old,
        resumed,
        abandoned: false,
        removed: run.counts.removed,
        written: run.counts.written,
        kept: run.counts.kept,
        rehashed: run.counts.rehashed,
        synced: run.counts.synced,
        barriers: SyncCounts::default(),
        carried,
        considered,
        git,
        timings: run.timings,
        notes: run.notes,
        tool_state,
    }
}
