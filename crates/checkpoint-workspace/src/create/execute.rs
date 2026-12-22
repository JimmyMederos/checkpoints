//! Running a plan: the intent record, the source checkpoint, `--abandon`.

use super::*;

/// Run a planned `ws new`. See the module docs.
pub fn execute(registry: &Registry, plan: NewPlan) -> Result<NewReport, CheckpointError> {
    let mut id = plan.resume.as_ref().map(|r| r.workspace_id.clone());
    let done = execute_plan(registry, plan, &mut id);
    done.map_err(|err| match &id {
        Some(id) => reach::with_the_way_on(registry, id, err),
        None => err,
    })
}

/// [`execute`]; `id` is set to the workspace's once it has one.
fn execute_plan(
    registry: &Registry,
    mut plan: NewPlan,
    id: &mut Option<String>,
) -> Result<NewReport, CheckpointError> {
    let started = Instant::now();
    #[cfg(target_os = "macos")]
    let authority = darwin::Creation::preflight(registry, &plan)?;
    // One run per interrupted workspace: the lock first, then the record
    // as it is now (another run may have finished or abandoned it).
    #[cfg(windows)]
    if plan.resume.is_none() && plan.request.durability == Durability::Durable {
        windows::writable_to_the_disk(&plan)?;
    }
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
        // Another project's is only dropped from this store.
        if !matches!(plan.reach, reach::Reach::Elsewhere(..)) {
            registry.gate_new(&stale.workspace_id)?;
        }
        // A resume keeps the mode the run was recorded with, whatever its
        // own flags: the record's `tree_synced` must stay true of every
        // tree the run builds (a record from before the field keeps the
        // flags').
        match now.create.as_ref().and_then(|c| c.tree_synced) {
            Some(true) => plan.request.durability = Durability::Durable,
            // Never taken for a promise that the run then keeps silent about.
            Some(false)
                if plan.request.resume == Resume::Continue
                    && plan.request.durability == Durability::Durable =>
            {
                return Err(fail(
                    "ws/new-sync-not-begun",
                    "this run began without --sync, and goes on as it began; nothing was \
                     changed. Go on without --sync, or let go of the run and begin again with it",
                ))
            }
            Some(false) => plan.request.durability = Durability::Recreatable,
            None => {}
        }
        let now = reach::follow(now, &plan.reach);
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
    *id = Some(record.workspace_id.clone());
    // A fresh run holds its own workspace's lock from before its intent is
    // written: an `--abandon` or `--continue` of the name meanwhile is busy.
    if _held.is_none() {
        #[cfg(not(target_os = "macos"))]
        let file = registry.create_lock(&record.workspace_id)?;
        #[cfg(target_os = "macos")]
        let file = authority.create_lock(&record.workspace_id)?;
        _held = Some(file);
    }
    let mut run = Run {
        registry,
        timings,
        notes,
        plan,
        record,
        #[cfg(target_os = "macos")]
        darwin: Some(authority),
        #[cfg(windows)]
        parent: None,
    };
    #[cfg(windows)]
    windows::hold_parent(&mut run);
    if let Method::Git { reason } = run.plan.method.clone() {
        run.notes.push(format!(
            "checked out by git, in private, then registered (slower): {reason}"
        ));
        if !resumed {
            let t = Instant::now();
            #[cfg(not(target_os = "macos"))]
            registry.begin_create(&run.record)?;
            #[cfg(target_os = "macos")]
            registry.locked("ws-new", || {
                let authority = run.darwin();
                authority.before_intent(registry, &run.plan)?;
                registry.begin_create_locked_at(&run.record, &authority.store)
            })?;
            run.timings.push(("intent", t.elapsed().as_millis() as u64));
            crash_point("ws-new:intent-recorded");
        }
    }
    let report = run_new(&mut run, resumed, source);
    #[cfg(target_os = "macos")]
    let report = report.map_err(|mut err| {
        if !err.message.contains("recovery is unavailable on macOS") {
            err.message.push_str(". ");
            err.message.push_str(INTERRUPTED_ON_MACOS);
        }
        err
    });
    let mut report = report?;
    crate::activity::journal::note(registry, Path::new(&report.record.path));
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

/// What a record says of the store that began its operation.
pub(crate) fn real_store(store: &Path) -> String {
    checkpoint_fs::ntfs::real_path(store)
        .unwrap_or_else(|_| store.to_path_buf())
        .to_string_lossy()
        .into_owned()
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
    // Both paths stage the tree in a private container of this operation's
    // own, and build its registration privately in the repository (design
    // section 2: P and S).
    let staging = Some(
        parent
            .join(format!("{STAGING_PREFIX}{id}-{op}"))
            .to_string_lossy()
            .into_owned(),
    );
    let tree_name = plan
        .target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let register = crate::registry::RegisterInfo {
        private: crate::register::admin::private_path(
            &plan.common_dir,
            &format!(".ckpt-wsnew-{id}-{op}"),
        )
        .to_string_lossy()
        .into_owned(),
        wid: crate::register::admin::free_id(&plan.common_dir, &tree_name),
        manifest: Vec::new(),
    };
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
        worktree: None,
        session: None,
        marker_nonce: nonce.clone(),
        reclaim: None,
        restore: None,
        recycle: None,
        recycled_from: None,
        store: Some(real_store(&plan.request.store)),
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
            git_temp: None,
            marker_nonce: nonce,
            started_at: now,
            finished_at: None,
            register: Some(register),
            // Both paths run one barrier over the staged tree only under
            // `--sync` (the slow path's checkout is git's, which syncs
            // nothing itself).
            tree_synced: Some(plan.request.durability == Durability::Durable),
            boot_id: crate::registry::current_boot_id(),
            tree_verified_at: None,
            store: Some(real_store(&plan.request.store)),
        }),
    })
}

/// `--abandon`: undo an interrupted `ws new` (design section 4, R3.1).
/// Before anything may have been public, everything private goes; after,
/// nothing is deleted. See [`abandon::abandon_run`].
pub(super) fn abandon(registry: &Registry, plan: NewPlan) -> Result<NewReport, CheckpointError> {
    let record = plan.resume.clone().expect("abandon plans carry the record");
    let run = Run {
        registry,
        timings: Vec::new(),
        notes: Vec::new(),
        plan,
        record,
        #[cfg(target_os = "macos")]
        darwin: None,
        #[cfg(windows)]
        parent: None,
    };
    let create = run.create().clone();
    let notes = abandon::abandon_run(&run)?;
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
            detail: "ckpt no longer records this workspace; what is left is said in the notes"
                .to_string(),
            commands: Vec::new(),
        },
        index_prepared: false,
        timings: Vec::new(),
        notes,
        #[cfg(windows)]
        access: None,
    })
}
