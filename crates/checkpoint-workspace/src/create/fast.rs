//! The fast path: stage the tree from the store, place it and write the
//! index from the placed files' stats.

use super::*;

/// One index row to stat: path, git mode, blob id, the size written.
pub(super) type StatRow = (Vec<u8>, u32, [u8; 20], Option<u64>);

/// Stat of every entry of `rows` under `root`, in parallel, each checked
/// against what was written.
#[cfg(unix)]
pub(super) fn stat_rows(
    root: &Path,
    rows: &[StatRow],
    threads: usize,
) -> Result<Vec<index::IndexEntry>, CheckpointError> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    let chunk = rows.len().div_ceil(threads.max(1)).max(256);
    let parts: Vec<Result<Vec<index::IndexEntry>, CheckpointError>> = std::thread::scope(|s| {
        let handles: Vec<_> = rows
            .chunks(chunk)
            .map(|part| {
                s.spawn(move || {
                    let mut out = Vec::with_capacity(part.len());
                    for (path, mode, oid, size) in part {
                        let full = root.join(std::ffi::OsStr::from_bytes(path));
                        let meta = std::fs::symlink_metadata(&full).map_err(|e| {
                            fail(
                                "ws/new-index",
                                format!(
                                    "{} could not be read back for the index: {e}",
                                    String::from_utf8_lossy(path)
                                ),
                            )
                        })?;
                        // What is there must be what was just written: the
                        // index is about to say so.
                        let kind_ok = match *mode {
                            MODE_LINK => meta.file_type().is_symlink(),
                            MODE_GITLINK => meta.is_dir(),
                            m => {
                                meta.file_type().is_file()
                                    && (meta.permissions().mode() & 0o111 != 0)
                                        == (m == checkpoint_gitread::MODE_EXEC)
                            }
                        };
                        if !kind_ok || size.is_some_and(|n| n != meta.len()) {
                            return Err(fail(
                                "ws/new-index",
                                format!(
                                    "{} is not what was just written (type, mode or size); \
                                     nothing was placed",
                                    String::from_utf8_lossy(path)
                                ),
                            ));
                        }
                        out.push(index::IndexEntry {
                            path: path.clone(),
                            mode: *mode,
                            oid: *oid,
                            stat: index::EntryStat::of(&meta),
                        });
                    }
                    Ok(out)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(fail("ws/new-index", "a stat thread panicked")))
            })
            .collect()
    });
    let mut all = Vec::with_capacity(rows.len());
    for part in parts {
        all.extend(part?);
    }
    Ok(all)
}

#[cfg(not(unix))]
pub(super) fn stat_rows(
    _root: &Path,
    _rows: &[StatRow],
    _threads: usize,
) -> Result<Vec<index::IndexEntry>, CheckpointError> {
    Err(fail("ws/new-index", "the index is built on Unix only"))
}

/// The fast path.
pub(super) fn fast(
    run: &mut Run<'_>,
    resumed: bool,
    source: Option<Source>,
) -> Result<NewReport, CheckpointError> {
    let durable = run.plan.request.durability == Durability::Durable;
    let mut imported = false;
    let mut files = 0;
    let mut links = 0;
    let mut bytes = 0;
    let mut synced = false;
    let mut prepared: Option<Arc<Vec<u8>>> = None;
    if resumed {
        if let Some(note) = run.recover_placing()? {
            run.notes.push(note);
        }
        // This run's tree, registered with git, whose marker went (a `git
        // clean -fdx` in it): it is still this workspace's tree when the
        // registration carries this run's lock, and only then (a worktree
        // anybody else made at the target is never marked: review round 6,
        // finding 1); the marker is written again and the run finishes.
        if !run.placed() && std::fs::symlink_metadata(&run.plan.target).is_ok() {
            let holds = git_holds(run);
            if holds.registered && matches!(ownership(run, &holds), Owned::Proven) {
                let tree = PlatformRootedDir::open(&run.plan.target)?;
                let marker = run
                    .registry
                    .marker_bytes(&run.record.workspace_id, &run.create().marker_nonce)?;
                tree.durable_write(MARKER_FILE, &marker, PublishOptions::DURABLE)?;
                run.notes.push(format!(
                    "{} is the worktree this run registered with git (it carries the run's \
                     lock) but had lost its marker; it was written again",
                    run.plan.target.display()
                ));
            } else {
                return Err(not_this_runs(run));
            }
        }
    }
    // Once the attach was recorded nothing is built again: a tree that is no
    // longer this run's placed one is only let go of (review round 7,
    // finding 3).
    if resumed && !run.placed() && run.create().phase != CREATE_INTENT {
        return Err(not_this_runs(run));
    }
    let placed_before = resumed && run.placed();
    // git was attached and recorded so before the run stopped: what is left
    // is the lock and the record, once the tree is still this run's.
    if placed_before && run.create().phase == CREATE_ATTACHED {
        return finish_attached(run);
    }
    let checkpoint;
    if placed_before {
        checkpoint = run.create().checkpoint.clone();
        run.notes
            .push("the tree was already in place; finishing git and the record".to_string());
    } else {
        if resumed && run.remove_staging()? {
            run.notes
                .push("removed the staging directory the interrupted run left".to_string());
        }
        if resumed && std::fs::symlink_metadata(&run.plan.target).is_ok() {
            return Err(not_this_runs(run));
        }
        // 1. The checkpoint. A fresh run found it in the cache, or stored
        // its objects already (its record is written below, with the
        // intent); a resumed run looks again.
        let source = match source {
            Some(source) => source,
            None => {
                let t = Instant::now();
                let mut notes = Vec::new();
                let (id, manifest, fresh) = checkpoint_for(&mut run.plan, &mut notes)?;
                run.notes.extend(notes);
                run.timings.push(("import", t.elapsed().as_millis() as u64));
                imported = fresh;
                if run.create().checkpoint.as_deref() != Some(id.as_str()) {
                    let op = run.create().op.clone();
                    let (updated, ()) =
                        run.registry
                            .update("ws-new", &run.record.workspace_id, |r| {
                                if r.state != STATE_CREATING
                                    || r.create.as_ref().map(|c| &c.op) != Some(&op)
                                {
                                    return Err(fail(
                                        "ws/busy",
                                        "the ws new record changed under this run",
                                    ));
                                }
                                r.base_checkpoint = Some(id.clone());
                                if let Some(c) = r.create.as_mut() {
                                    c.checkpoint = Some(id.clone());
                                }
                                Ok(())
                            })?;
                    run.record = updated;
                }
                Source::Cached(id, manifest)
            }
        };
        let manifest = match &source {
            Source::Cached(_, manifest) => manifest.clone(),
            Source::Prepared(prepared) => prepared.manifest.clone(),
        };
        // 2. Stage, mark, stat, sync. A fresh run writes its record (and,
        // after an import, the import's record and head, in the same store
        // lock) while the tree is written; both are durable before the
        // rename.
        let t = Instant::now();
        let tree = run.plan.tree.clone().expect("a fast plan has its tree");
        let registry = run.registry.clone();
        let mut record = run.record.clone();
        let request = run.plan.request.clone();
        let intent_work = move || -> IntentDone {
            match source {
                Source::Cached(id, _) => {
                    record.base_checkpoint = Some(id.clone());
                    if let Some(c) = record.create.as_mut() {
                        c.checkpoint = Some(id);
                    }
                    if !resumed {
                        registry.begin_create(&record)?;
                    }
                    Ok((record, None))
                }
                Source::Prepared(prepared) => {
                    let done = import::publish(
                        &request.store,
                        request.project_id.as_deref().unwrap_or(""),
                        request.root_id.as_deref().unwrap_or(""),
                        *prepared,
                        &mut |id| {
                            record.base_checkpoint = Some(id.to_string());
                            if let Some(c) = record.create.as_mut() {
                                c.checkpoint = Some(id.to_string());
                            }
                            registry.begin_create_locked(&record)
                        },
                    )?;
                    Ok((record, Some(done)))
                }
            }
        };
        // With crash seams armed the records are written first, on this
        // thread, so each seam names one state (and a seam never fires on a
        // thread that cannot write its announcement).
        let armed = std::env::var("CHECKPOINT_ALLOW_CRASH_POINTS").as_deref() == Ok("1");
        let mut serial: Option<(IntentDone, u64)> = None;
        let mut pending = Some(intent_work);
        if armed {
            let t = Instant::now();
            let work = pending.take().expect("set above");
            let done = work();
            let failed = done.is_err();
            serial = Some((done, t.elapsed().as_millis() as u64));
            if failed {
                let (done, _) = serial.take().expect("set above");
                done?;
            }
            if !resumed {
                crash_point("ws-new:intent-recorded");
            }
        }
        let (written, intent_done) = std::thread::scope(|scope| {
            let handle = pending.take().map(|work| {
                scope.spawn(move || {
                    let t = Instant::now();
                    let done = work();
                    (done, t.elapsed().as_millis() as u64)
                })
            });
            let mut handle = handle;
            let mut intent_done = serial.take();
            let mut before_place = || -> Result<(), CheckpointError> {
                if let Some(handle) = handle.take() {
                    intent_done = Some(handle.join().unwrap_or_else(|_| {
                        (Err(fail("ws/new-intent", "the record writer panicked")), 0)
                    }));
                }
                match &intent_done {
                    Some((Err(err), _)) => Err(err.clone()),
                    _ => Ok(()),
                }
            };
            let written = stage_and_place(run, &tree, &manifest, durable, &mut before_place);
            // A failure before the join: still wait for the writer, so its
            // record is known to exist (or not) before it is discarded.
            let _ = before_place();
            (written, intent_done)
        });
        let mut intent_ms = None;
        if let Some((done, ms)) = intent_done {
            intent_ms = Some(ms);
            match done {
                Ok((record, done)) => {
                    run.record = record;
                    if let Some(done) = done {
                        imported = true;
                        run.notes.push(import_note(&tree, &done));
                    }
                }
                Err(err) => {
                    let _ = run.remove_staging();
                    return Err(err);
                }
            }
        }
        checkpoint = run.create().checkpoint.clone();
        if let Some(ms) = intent_ms {
            run.timings.push(("intent", ms));
        }
        let (report, index_bytes, laps) = match written {
            Ok(done) => done,
            // Placed, not synced: the record stays `creating` (--continue).
            Err(err) if err.code == "ws/new-placed-not-durable" => return Err(err),
            Err(err) => {
                // A stored tree that is not git's is forgotten: the next run
                // imports it again.
                if err.code == "ws/new-content-mismatch" {
                    import::forget(&run.plan.request.store, &tree);
                }
                // Nothing placed: the container goes, and so does the record
                // (it never was a workspace).
                let _ = run.remove_staging();
                let op = run.create().op.clone();
                let _ = run.registry.discard_create(&run.record.workspace_id, &op);
                return Err(err);
            }
        };
        run.timings.push(("write", t.elapsed().as_millis() as u64));
        run.timings.extend(laps);
        files = report.0;
        links = report.1;
        bytes = report.2;
        synced = report.3;
        prepared = Some(Arc::new(index_bytes));
    }
    crash_point("ws-new:placed-git-unattached");

    // 3. Git.
    let t = Instant::now();
    let parent = PlatformRootedDir::open(&run.parent_path())?;
    let mut new_branch = run.plan.new_branch;
    if resumed && new_branch {
        // An interrupted run may have created the branch already.
        if let Some(branch) = &run.plan.branch {
            let full = format!("refs/heads/{branch}");
            if let Ok(out) = git_run(
                &run.plan.common_dir,
                &["rev-parse", "--verify", "--quiet", &full],
            ) {
                if git_text(out) == run.plan.commit {
                    new_branch = false;
                }
            }
        }
    }
    let attach = Attach {
        common_dir: run.plan.common_dir.clone(),
        branch: run.plan.branch.clone(),
        head: run.plan.commit.clone(),
        new_branch,
        prepared_index: prepared.clone(),
        durable,
        cwd: Some(run.plan.request.project_root.clone()),
        lock: Some(lock_reason(run)),
    };
    let scratch = Scratch {
        name: run.git_temp_name(),
        tree: run.target_name(),
    };
    let git = crate::restore::git::attach(&attach, &parent, &run.plan.target, &scratch);
    run.timings.push(("git", t.elapsed().as_millis() as u64));
    if git.kind != "attached" {
        // Git refused for good before it held anything of the tree (a
        // branch made meanwhile, a `.git` of the owner's in it): ckpt lets
        // go of the tree and keeps every file where it is (H148). A
        // registration git made but did not hand over, or a refusal another
        // attempt may not meet (a timeout, a lock), keeps the record, so
        // --continue can finish.
        let holds = git_holds(run);
        // git's own commands are said in the text too, not only in --json.
        let by_hand = if git.commands.is_empty() {
            String::new()
        } else {
            format!(" By hand: `{}`.", git.commands.join("`; `"))
        };
        if !holds.has_it() && permanent_git_refusal(&git.detail) {
            let told = release(run, &holds, None, Some(git_said(&git.detail)))?;
            return Err(refusal(
                "ws/new-git-failed",
                told,
                JsonObject::from([(
                    "target",
                    JsonValue::from(run.plan.target.to_string_lossy().as_ref()),
                )]),
            ));
        }
        let told = holds.told(run);
        // What git holds that this run cannot prove is its own (a
        // registration that took the tree over at `repair`, one without the
        // run's lock) is never finished: `--abandon` is the way out, and
        // says so (review round 6, finding 3).
        let next = match ownership(run, &holds) {
            Owned::Proven => format!(
                "fix what git reported, then `ckpt ws new {} --continue`, or `--abandon`",
                run.record.name
            ),
            Owned::NotOurs(why) => format!(
                "{why}: `--continue` cannot finish it, and `ckpt ws new {} --abandon` lets go \
                 of it and keeps the tree, its branch and every commit",
                run.record.name
            ),
        };
        return Err(refusal(
            "ws/new-git-failed",
            format!(
                "the files are in place at {}, but registering them with git did not finish: \
                 {}.{told} The workspace is recorded as `creating`; {next}.{by_hand}",
                run.plan.target.display(),
                git.detail,
            ),
            JsonObject::from([(
                "commands",
                JsonValue::Array(
                    git.commands
                        .iter()
                        .map(|c| JsonValue::from(c.as_str()))
                        .collect(),
                ),
            )]),
        ));
    }
    // The attach is recorded before ckpt's lock on the registration goes:
    // from here on the record and the marker prove it is this run's.
    let op = run.create().op.clone();
    let (updated, ()) = run
        .registry
        .update("ws-new", &run.record.workspace_id, |r| {
            if r.state != STATE_CREATING || r.create.as_ref().map(|c| &c.op) != Some(&op) {
                return Err(fail("ws/busy", "the ws new record changed under this run"));
            }
            if let Some(c) = r.create.as_mut() {
                c.phase = CREATE_ATTACHED.to_string();
            }
            Ok(())
        })?;
    run.record = updated;
    unlock_ours(run)?;
    crash_point("ws-new:attached-record-unfinished");

    // 4. Ready.
    let t = Instant::now();
    let record = ready(run, checkpoint.clone())?;
    run.timings.push(("record", t.elapsed().as_millis() as u64));
    Ok(NewReport {
        record,
        method: Method::Fast,
        commit: run.plan.commit.clone(),
        branch: run.plan.branch.clone(),
        checkpoint,
        imported,
        files,
        links,
        bytes,
        synced,
        resumed,
        index_prepared: prepared.is_some(),
        git,
        timings: run.timings.clone(),
        notes: run.notes.clone(),
    })
}

/// Files, links, bytes, synced; the index; where the time went.
pub(super) type Staged = ((u64, u64, u64, bool), Vec<u8>, Vec<(&'static str, u64)>);

/// Lap times.
pub(super) struct Laps {
    at: Instant,
    laps: Vec<(&'static str, u64)>,
}

impl Laps {
    fn new() -> Laps {
        Laps {
            at: Instant::now(),
            laps: Vec::new(),
        }
    }

    fn lap(&mut self, name: &'static str) {
        self.laps.push((name, self.at.elapsed().as_millis() as u64));
        self.at = Instant::now();
    }
}

pub(super) fn stage_and_place(
    run: &Run<'_>,
    tree: &GitTree,
    manifest: &TreeManifest,
    durable: bool,
    before_place: &mut dyn FnMut() -> Result<(), CheckpointError>,
) -> Result<Staged, CheckpointError> {
    let parent_path = run.parent_path();
    if run.plan.make_parent {
        match std::fs::create_dir(&parent_path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(fail(
                    "ws/new-no-parent",
                    format!("cannot create {}: {err}", parent_path.display()),
                ))
            }
        }
        refuse_unsafe_parent(&parent_path)?;
    }
    let mut laps = Laps::new();
    let parent = PlatformRootedDir::open(&parent_path)?;
    let sname = run
        .staging_name()
        .ok_or_else(|| fail("ws/new-staging", "the record names no staging directory"))?;
    let container = parent.create_child_root_exclusive(&sname).map_err(|err| {
        fail(
            "ws/new-staging",
            format!(
                "cannot create {}: {}",
                parent_path.join(&sname).display(),
                err.message
            ),
        )
    })?;
    parent.chmod_dir(&sname, 0o700)?;
    if container.identity().device != parent.identity().device {
        return Err(fail(
            "ws/new-staging",
            format!(
                "the staging directory is on another volume than {}",
                parent_path.display()
            ),
        ));
    }
    let mut fresh = container.create_fresh_tree("tree")?;
    let checkout = manifest_for_checkout(manifest, umask())?;
    let reader = StoreReader::new(&run.plan.request.store);
    let rplan = fresh_plan(&checkout, fresh.name_semantics())?;
    // Every file's mtime is pinned to the last instant of the second before
    // the write began. The index is written after, in this second or a
    // later one, so git's racy-clean rule (an entry whose mtime is not older
    // than the index, compared in whole seconds by default builds) never
    // applies and `git status` trusts the stat data instead of re-reading
    // every file (HAZARDS H147).
    let pinned = pinned_mtime(std::time::SystemTime::now());
    let options = FreshOptions {
        durability: run.plan.request.durability,
        threads: run.plan.request.threads,
        mtime: Some(pinned),
        ..FreshOptions::default()
    };
    let sync_each = durable && !checkpoint_fs::FILESYSTEM_SYNC_AVAILABLE;
    laps.lap("write.plan");
    // Every blob is checked against the git object id the index will name
    // for its path as it is written: the index is true by construction,
    // whatever the cache or the checkpoint says (HAZARDS H146).
    let checked = GitChecked::new(&reader.blobs, tree, &checkout)?;
    let written = write_fresh_tree(&mut fresh, &rplan, &checked, &options, sync_each)?;
    laps.lap("write.files");
    if let Some((path, _)) = written.inert.first() {
        return Err(fail(
            "ws/new-write-failed",
            format!("{path} lies inside a protected boundary and was not written"),
        ));
    }
    // Gitlinks: the empty directory git makes for each.
    if !tree.gitlinks.is_empty() {
        let mut dirs: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for gitlink in &tree.gitlinks {
            let mut prefix = String::new();
            for part in gitlink.split('/') {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(part);
                dirs.insert(prefix.clone());
            }
        }
        let missing: Vec<&str> = dirs
            .iter()
            .map(String::as_str)
            .filter(|d| fresh.root().metadata(d).ok().flatten().is_none())
            .collect();
        fresh.create_dirs(missing.iter().copied())?;
    }
    let root = fresh.finish();
    let marker = run
        .registry
        .marker_bytes(&run.record.workspace_id, &run.create().marker_nonce)?;
    root.durable_write(
        MARKER_FILE,
        &marker,
        if durable {
            PublishOptions::DURABLE
        } else {
            PublishOptions::ATOMIC_ONLY
        },
    )?;
    laps.lap("write.marker");
    // The index, from the stat of each entry in the private container.
    let sizes: std::collections::HashMap<&str, u64> = checkout
        .entries()
        .iter()
        .filter_map(|e| match e {
            ManifestEntry::File { path, size, .. } => size.map(|n| (path.as_str(), n)),
            ManifestEntry::Link { path, target } => Some((path.as_str(), target.len() as u64)),
        })
        .collect();
    let mut rows: Vec<StatRow> = tree
        .rows
        .iter()
        .map(|r| {
            (
                r.path.as_bytes().to_vec(),
                r.mode,
                r.oid.0,
                sizes.get(r.path.as_str()).copied(),
            )
        })
        .collect();
    for (gitlink, oid) in &tree.gitlink_oids {
        // Gitlinks keep their commit id; git never compares their stat.
        rows.push((gitlink.as_bytes().to_vec(), MODE_GITLINK, oid.0, None));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let tree_path = parent_path.join(&sname).join("tree");
    let entries = stat_rows(&tree_path, &rows, run.plan.request.threads.clamp(1, 8))?;
    let index_bytes = index::encode(&entries)?;
    laps.lap("write.index");
    let mut synced = false;
    if durable {
        synced = root.sync_filesystem().map_err(|err| {
            fail(
                "ws/new-not-durable",
                format!(
                    "the new tree could not be made durable ({}); it was not placed",
                    err.message
                ),
            )
        })?;
    }
    drop(root);
    // The record naming this container (and the tree's marker) is durable
    // before the tree can appear at the target.
    before_place()?;
    crash_point("ws-new:staged-unplaced");
    // The sentinel says, durably, that the tree is being placed: from here
    // on nothing treats the container's tree as staging to delete; a run
    // that finds it finishes the placement instead (H148).
    container.durable_write(PLACING, b"placing\n", PublishOptions::DURABLE)?;
    crash_point("ws-new:placing-recorded");
    // Place: one no-replace rename. Whatever appeared at the target wins.
    let target_name = run.target_name();
    if let Err(err) = container.rename_noreplace_into("tree", &parent, &target_name) {
        // The rename did not happen: the tree was never placed, and the
        // sentinel goes so its staging can be removed as such.
        let _ = container.remove_entry(PLACING);
        return Err(match std::fs::symlink_metadata(&run.plan.target) {
            Ok(_) => fail(
                "ws/new-target-appeared",
                format!(
                    "{} appeared while the workspace was being written; nothing at it was \
                     touched and the tree was not placed",
                    run.plan.target.display()
                ),
            ),
            Err(_) => fail(
                "ws/new-place-failed",
                format!("could not rename the tree into place: {}", err.message),
            ),
        });
    }
    // The rename is made durable in every mode: under --no-sync the tree's
    // bytes may tear, but the state ckpt's next run reads (placed, or still
    // staged under the sentinel) must not.
    if let Err(err) = parent.sync_directory("") {
        return Err(fail(
            "ws/new-placed-not-durable",
            format!(
                "the tree was placed at {} but its directory could not be synced ({}); the \
                 workspace is recorded as `creating`: run `ckpt ws new {} --continue`",
                run.plan.target.display(),
                err.message,
                run.record.name
            ),
        ));
    }
    let _ = container.remove_entry(PLACING);
    drop(container);
    let _ = parent.remove_empty_dir(&sname);
    laps.lap("write.place");
    Ok((
        (written.files, written.links, written.bytes, synced),
        index_bytes,
        laps.laps,
    ))
}

/// The store's blobs, each also hashed as a git blob and compared with the
/// id the commit's tree has at the paths that name it.
pub(crate) struct GitChecked<'a> {
    inner: &'a checkpoint_cas::BlobReader,
    /// Content address -> git blob id.
    expect: std::collections::HashMap<String, Oid>,
}

pub(super) fn content_mismatch(why: String) -> CheckpointError {
    fail(
        "ws/new-content-mismatch",
        format!(
            "the stored copy of this commit's tree does not match git's ({why}); nothing was \
             placed. Run `ckpt ws new` again: the tree is imported afresh"
        ),
    )
}

impl<'a> GitChecked<'a> {
    /// The expectations, refused before anything is written when the
    /// manifest and the tree do not name the same paths, a link's target is
    /// not its blob, or one content address stands for two git blobs.
    pub(crate) fn new(
        inner: &'a checkpoint_cas::BlobReader,
        tree: &GitTree,
        manifest: &TreeManifest,
    ) -> Result<GitChecked<'a>, CheckpointError> {
        let rows: std::collections::HashMap<&str, &import::Row> =
            tree.rows.iter().map(|r| (r.path.as_str(), r)).collect();
        if rows.len() != manifest.entries().len() {
            return Err(content_mismatch(format!(
                "{} paths in the tree, {} in the checkpoint",
                rows.len(),
                manifest.entries().len()
            )));
        }
        let mut expect: std::collections::HashMap<String, Oid> =
            std::collections::HashMap::with_capacity(rows.len());
        for entry in manifest.entries() {
            let row = rows
                .get(entry.path())
                .ok_or_else(|| content_mismatch(format!("{} is not in the tree", entry.path())))?;
            match entry {
                ManifestEntry::Link { target, .. } => {
                    let oid = checkpoint_gitread::hash_object("blob", target.as_bytes())
                        .map_err(|e| content_mismatch(e.to_string()))?;
                    if row.mode != MODE_LINK || oid != row.oid {
                        return Err(content_mismatch(format!("the link {}", row.path)));
                    }
                }
                ManifestEntry::File { hash, .. } => {
                    let hash = hash
                        .clone()
                        .ok_or_else(|| content_mismatch(format!("{} has no address", row.path)))?;
                    if row.mode == MODE_LINK {
                        return Err(content_mismatch(format!("{} is a link in git", row.path)));
                    }
                    if let Some(other) = expect.insert(hash, row.oid) {
                        if other != row.oid {
                            return Err(content_mismatch(format!(
                                "{} shares a content address with a different git blob",
                                row.path
                            )));
                        }
                    }
                }
            }
        }
        Ok(GitChecked { inner, expect })
    }
}

impl checkpoint_reconcile::VerifiedBlobs for GitChecked<'_> {
    fn read_verified(
        &self,
        hash: &checkpoint_format::ContentHash,
        limit: u64,
    ) -> Result<Vec<u8>, CheckpointError> {
        let bytes = self.inner.read_verified(hash, limit)?;
        let want = self
            .expect
            .get(hash.as_str())
            .ok_or_else(|| content_mismatch(format!("{} is not expected", hash.as_str())))?;
        let got = checkpoint_gitread::hash_object("blob", &bytes)
            .map_err(|e| content_mismatch(e.to_string()))?;
        if &got != want {
            return Err(content_mismatch(format!(
                "content {} is git blob {}, the tree names {}",
                &hash.as_str()[..12],
                got.to_hex(),
                want.to_hex()
            )));
        }
        Ok(bytes)
    }

    fn size_hint(&self, hash: &checkpoint_format::ContentHash) -> Option<u64> {
        self.inner.size_hint(hash)
    }
}

/// The last instant of the whole second before `now`.
pub(super) fn pinned_mtime(now: std::time::SystemTime) -> std::time::SystemTime {
    let secs = now
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    std::time::UNIX_EPOCH + Duration::from_secs(secs) - Duration::from_nanos(1)
}
