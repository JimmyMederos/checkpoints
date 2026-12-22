//! Running a restore: stage the rescue privately, check it, place it, and
//! re-attach git.

use super::*;
use crate::register::evidence::SENTINEL;

impl Run<'_> {
    pub(super) fn id(&self) -> &str {
        &self.plan.record.workspace_id
    }

    pub(super) fn target_name(&self) -> Result<String, CheckpointError> {
        self.plan
            .target
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .ok_or_else(|| git::no_parent(&self.plan.target))
    }

    pub(super) fn parent_path(&self) -> Result<PathBuf, CheckpointError> {
        self.plan
            .target
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| git::no_parent(&self.plan.target))
    }

    /// An earlier run had begun to register the tree, and this one restores the
    /// files alone: the private registration goes (nothing of it was public, or
    /// the plan would finish it), before the record forgets it.
    pub(super) fn drop_unused_registration(&mut self) {
        let register = self
            .plan
            .resume
            .as_ref()
            .and_then(|op| op.register.as_ref());
        let git = self
            .plan
            .record
            .reclaim
            .as_ref()
            .and_then(|i| i.git.as_ref());
        let common = git.and_then(|git| git.common_dir.as_deref());
        let (Some(info), Some(common)) = (register, common) else {
            return;
        };
        if matches!(self.plan.git, GitPlan::Attach(_)) {
            return;
        }
        let (common, private) = (Path::new(common), Path::new(&info.private));
        if let Err(why) = crate::register::admin::remove_private(common, private) {
            self.plan.notes.push(format!(
                "{} in the repository, which the earlier run made, could not be removed ({why}); \
                 git never reads it",
                info.private
            ));
        }
    }

    /// Step 1, under the store lock: the record is still what the plan saw;
    /// nothing else claims the target or the name; the head's rescue stamp
    /// comes off; the record says `restoring`.
    pub(super) fn claim(&mut self, placed: bool) -> Result<(), CheckpointError> {
        let id = self.id().to_string();
        let resume = self.plan.resume.clone();
        let target = self.op.target.clone();
        let name = self.op.name.clone();
        let head = self.plan.head.clone();
        let mut op = self.op.clone();
        let store = self.store.clone();
        let nonce = match &resume {
            Some(earlier) => earlier.marker_nonce.clone(),
            None => new_hex(16)?,
        };
        let recorded = self.registry.with_store_lock("ws-restore", || {
            let listing = self.registry.list()?;
            let mut record = listing
                .records
                .iter()
                .find(|r| r.workspace_id == id)
                .cloned()
                .ok_or_else(|| {
                    refusal(
                        "ws/no-such-workspace",
                        format!("workspace {id} is no longer registered"),
                        JsonObject::new(),
                    )
                })?;
            self.registry.settle_owner(&mut record)?;
            let same = match &resume {
                None => crate::registry::is_history(&record.state),
                Some(earlier) => {
                    record.state == STATE_RESTORING
                        && record.restore.as_ref().is_some_and(|r| r.op == earlier.op)
                }
            };
            if !same || record.marker_nonce != self.plan.record.marker_nonce {
                return Err(refusal(
                    "ws/busy",
                    format!(
                        "{} changed after the restore looked at it (it is {} now); nothing was \
                         written. Run the restore again",
                        record.name, record.state
                    ),
                    JsonObject::new(),
                ));
            }
            for other in listing
                .records
                .iter()
                .filter(|r| r.workspace_id != id && !crate::registry::is_history(&r.state))
            {
                let theirs = other
                    .restore
                    .as_ref()
                    .filter(|o| o.in_progress())
                    .map(|o| o.target.as_str());
                let same =
                    |p: &str| checkpoint_fs::ntfs::same_path(Path::new(p), Path::new(&target));
                if same(&other.path) || theirs.is_some_and(same) || other.name == name {
                    return Err(refusal(
                        "ws/busy",
                        format!(
                            "workspace {} ({}) claimed {} or the name `{name}` after the \
                             restore looked; nothing was written",
                            other.name, other.workspace_id, target
                        ),
                        JsonObject::new(),
                    ));
                }
            }
            // The plan's look at nesting took no lock: judged again from the
            // listing under it, before anything is written.
            let at = Path::new(&target);
            let fold = at
                .parent()
                .is_some_and(|p| checkpoint_fs::name_semantics_at(p).folds_boundaries());
            let allowed = super::plan::original_outer(&record, at, resume.is_none());
            let mut notes = Vec::new();
            let nested =
                super::plan::claim_blockers(&listing, &record, at, fold, allowed, &mut notes);
            #[cfg(windows)]
            let nested = nested
                .into_iter()
                .chain(windows::damaged(self.registry, &listing, at));
            if let Some(blocker) = nested.into_iter().next() {
                return Err(refusal(
                    blocker.code,
                    format!("{}; nothing was written", blocker.message),
                    JsonObject::new(),
                ));
            }
            if let Some(earlier) = &resume {
                op.staging = earlier.staging.clone();
                op.staging_left = earlier.staging_left.clone();
                op.started_at = earlier.started_at.clone();
                op.tree_identity = earlier.tree_identity.clone();
                op.git_temp = earlier.git_temp.clone();
                // Files alone now (the branch moved on, say): the registration
                // that was begun is none of this attempt's.
                let attaches = matches!(self.plan.git, GitPlan::Attach(_));
                op.register = earlier.register.clone().filter(|_| attaches);
                // An attach the earlier run recorded is not run again (the
                // owner may have staged since); the one rule still checks
                // it by its lock, which stays on until the record is ready.
                if placed {
                    op.git = earlier.git.clone();
                }
                // A registration's phase is the decider's to read as it was
                // (finding 2): never rolled back here, so its publication
                // history and its unanswered facts reach `resume::next`.
                // A plain restore whose tree is not at the target starts a
                // new attempt; a container of the earlier one that may hold
                // a tree that was public keeps that in itself first.
                op.phase = if placed || op.register.is_some() {
                    earlier.phase.clone()
                } else {
                    if crate::register::evidence::may_have_been_public(&earlier.phase, false) {
                        abandon::mark_public(&mut op.staging, &earlier.target)?;
                    }
                    // None of them is this attempt's (H195).
                    let before = std::mem::take(&mut op.staging);
                    op.staging_left.extend(before);
                    RESTORE_INTENT.to_string()
                };
            } else if let Some(abandoned) = record
                .restore
                .as_ref()
                .filter(|r| r.phase == RESTORE_ABANDONED)
            {
                // Leftovers an abandoned attempt could not remove stay named,
                // apart from what this operation makes (H195).
                op.staging_left = abandoned
                    .staging
                    .iter()
                    .chain(&abandoned.staging_left)
                    .filter(|p| !crate::staging::gone(Path::new(p)))
                    .cloned()
                    .collect();
            }
            // On Windows every container of an operation is beside its target.
            // One that an attempt somewhere else left is named by this run's
            // plan and report.
            #[cfg(windows)]
            for list in [&mut op.staging, &mut op.staging_left] {
                list.retain(|path| attach::is_for(path, &target));
            }
            op.marker_nonce = nonce.clone();
            record.state = STATE_RESTORING.to_string();
            record.restore = Some(op.clone());
            record.last_seen_at = now_iso();
            self.registry.write_locked(&record)?;
            // The rescue is this restore's only source: unstamped, GC
            // retention never closes it (a workspace head without the stamp
            // is a live save line). AFTER the record: a crash between the two
            // leaves a `restoring` record (which `ws list` shows, and whose
            // next run unstamps), never a reclaimed one whose rescue silently
            // stopped ageing (review F10). Stamped again if abandoned.
            let publisher = Publisher::open(&store)?;
            HeadStore::new(&publisher).unstamp_workspace_rescue(&head, &id)?;
            Ok(record)
        })?;
        let fallback = self.op.clone();
        self.op = recorded.restore.clone().unwrap_or(fallback);
        self.plan.record = recorded;
        Ok(())
    }

    /// Write `self.op` to the record, under the store lock, if the record is
    /// still this operation's.
    pub(super) fn record_op(&mut self) -> Result<(), CheckpointError> {
        let op = self.op.clone();
        let (record, ()) =
            self.registry
                .update("ws-restore", &self.plan.record.workspace_id, |r| {
                    match r.restore.as_ref() {
                        Some(current) if r.state == STATE_RESTORING && current.op == op.op => {
                            r.restore = Some(op.clone());
                            Ok(())
                        }
                        _ => Err(refusal(
                            "ws/busy",
                            "the restore record changed under this run",
                            JsonObject::new(),
                        )),
                    }
                })?;
        self.plan.record = record;
        Ok(())
    }

    /// Steps 2 to 5, for a restore that attaches no git.
    pub(super) fn stage_and_place(&mut self) -> Result<(), CheckpointError> {
        self.stage()?;
        self.place_plain()
    }

    /// Steps 2 to 4: the rescue staged in a new private container,
    /// verified exactly, made durable, marked; its identity and phase
    /// `staged` recorded.
    pub(super) fn stage(&mut self) -> Result<(), CheckpointError> {
        let parent_path = self.parent_path()?;
        self.target_name()?;
        let parent = self.open_parent()?;
        self.still_there(&parent)?;
        let sname = format!("{STAGING_PREFIX}{}-{}", self.id(), new_hex(4)?);
        let spath = parent_path.join(&sname);
        // Named in the record BEFORE it exists: a crash after the mkdir
        // leaves a container the record still names.
        self.op.staging.push(spath.to_string_lossy().into_owned());
        self.record_op()?;
        let container = parent.create_private_child_root(&sname).map_err(|err| {
            refusal(
                "ws/restore-staging-unavailable",
                format!("cannot create {}: {}", spath.display(), err.message),
                JsonObject::new(),
            )
        })?;
        parent.chmod_dir(&sname, 0o700)?;
        self.made_shared = crate::staging::shared(&spath).is_some();
        if container.identity().device != parent.identity().device {
            return Err(refusal(
                "ws/restore-staging-unavailable",
                format!(
                    "{} is on another volume than {}, so a tree built there could not be \
                     renamed into place atomically",
                    spath.display(),
                    parent_path.display()
                ),
                JsonObject::new(),
            ));
        }
        self.staging = Some(Staging {
            name: sname.clone(),
            path: spath.clone(),
            container: container.try_clone()?,
        });
        self.parent = Some(parent.try_clone()?);
        // `tree` is made here, exclusively, so it is this run's own directory
        // and not one somebody made in the moment before the chmod.
        let mut fresh = container.create_fresh_workspace_tree("tree")?;

        // 2. Materialize: the fresh-tree writer `ckpt materialize` uses
        // (each directory made once, entries written a directory at a time
        // through one reopened and identity-checked handle, each file created
        // at its final name, every blob verified as it is read), under the
        // name rules of the staging tree's own filesystem.
        let reader = StoreReader::new(&self.store);
        let manifest = source_manifest(&reader, &self.plan.checkpoints).map_err(|why| {
            refusal(
                "ws/rescue-unverified",
                format!("the rescue's manifest could not be read: {why}"),
                JsonObject::new(),
            )
        })?;
        #[cfg(windows)]
        let _step = crate::reclaim::progress_step("writing the tree and comparing it");
        let rplan = fresh_plan(&manifest, fresh.name_semantics())?;
        let written = write_fresh_tree(
            &mut fresh,
            &rplan,
            &reader.blobs,
            &FreshOptions::default(),
            !checkpoint_fs::FILESYSTEM_SYNC_AVAILABLE,
        );
        if let Err(error) = written {
            let code = if error.code.starts_with("cas/") {
                "ws/rescue-unverified"
            } else {
                "ws/restore-write-failed"
            };
            let path = error
                .detail
                .get("path")
                .and_then(JsonValue::as_str)
                .unwrap_or("a file")
                .to_string();
            return Err(refusal(
                code,
                format!(
                    "writing {path} into the staging tree failed: {}",
                    error.message
                ),
                JsonObject::from([("code", JsonValue::from(error.code))]),
            ));
        }
        crash_point("ws-restore:files-written-unverified");

        // Only Linux has a barrier for a whole volume. Every file was flushed as
        // it was written; here are the folders that hold their names.
        #[cfg(not(target_os = "linux"))]
        match fresh.sync_directories() {
            Ok(true) => {}
            answer => {
                return Err(refusal(
                    "ws/restore-not-durable",
                    format!(
                        "the restored files could not be made durable ({}); nothing was placed",
                        answer.map_or_else(
                            |err| err.message,
                            |_| "the volume does not flush folders".to_string()
                        )
                    ),
                    JsonObject::new(),
                ))
            }
        }

        // 3. Verify exactly, look for mounts, make it durable. The tree's
        // root handle is the one opened when it was created, before anything
        // was written into it, so the barrier below reports a writeback error
        // any of those writes met (H132).
        let tree = fresh.finish();
        verify_tree(
            &self.store,
            &spath.join("tree"),
            &tree,
            &manifest,
            &self.plan.checkpoint,
        )?;
        refuse_mounts(&spath)?;
        match tree.sync_filesystem() {
            Ok(_) => {}
            Err(err) => {
                return Err(refusal(
                    "ws/restore-not-durable",
                    format!(
                        "the restored files could not be made durable ({}); nothing was placed",
                        err.message
                    ),
                    JsonObject::new(),
                ))
            }
        }

        // 4. Marker and identity.
        let marker = self
            .registry
            .marker_bytes(self.id(), &self.op.marker_nonce)?;
        tree.durable_write(MARKER_FILE, &marker, PublishOptions::DURABLE)?;
        let identity = identity_of(&container, "tree").ok_or_else(|| {
            refusal(
                "ws/restore-staging-unavailable",
                "the staged tree's identity cannot be read",
                JsonObject::new(),
            )
        })?;
        self.op.tree_identity = Some(identity.clone());
        self.op.phase = RESTORE_STAGED.to_string();
        self.record_op()?;
        crash_point("ws-restore:staged-recorded-unplaced");
        pause_point("ws-restore:staged-before-rename");
        Ok(())
    }

    /// Nobody else can write in the container that the tree is placed from,
    /// unless its file system let them from the start.
    pub(super) fn unshared(&self) -> Result<(), CheckpointError> {
        if self.made_shared {
            return Ok(());
        }
        let staging = attach::staging_of(&self.op, &self.parent_path()?);
        match crate::staging::shared(&staging) {
            Some(why) => Err(crate::staging::not_placed_from(&staging, &why)),
            None => Ok(()),
        }
    }

    fn open_parent(&self) -> Result<PlatformRootedDir, CheckpointError> {
        let path = self.parent_path()?;
        PlatformRootedDir::open(&path).map_err(|err| match std::fs::symlink_metadata(&path) {
            Err(gone) if crate::staging::is_gone(&gone) => self.parent_moved(),
            _ => err,
        })
    }

    /// [`Run::still_there`] of the folder that this run holds, or from here on
    /// holds when an earlier run staged the tree.
    pub(super) fn same_place(&mut self) -> Result<(), CheckpointError> {
        let parent = match self.parent.take() {
            Some(parent) => parent,
            None => self.open_parent()?,
        };
        let answer = self.still_there(&parent);
        self.parent = Some(parent);
        answer
    }

    /// The parent path still leads, with no link on the way, to the directory
    /// held since the start: the record will name this path. On Windows it may
    /// still hold a workspace, too.
    pub(super) fn still_there(&self, parent: &PlatformRootedDir) -> Result<(), CheckpointError> {
        let parent_path = self.parent_path()?;
        let same = PlatformRootedDir::open(&parent_path)
            .is_ok_and(|now| now.identity() == parent.identity());
        match leads_here(&parent_path) {
            Err(err) if err.code != MOVED => Err(err),
            Ok(()) if same => Ok(()),
            _ => Err(self.parent_moved()),
        }
    }

    fn parent_moved(&self) -> CheckpointError {
        let parent = self.plan.target.parent().unwrap_or(&self.plan.target);
        moved(parent)
    }

    pub(super) fn appeared(&self, what: &str) -> CheckpointError {
        refusal(
            "ws/restore-target-appeared",
            format!(
                "{} {what} while the restore was being prepared. Nothing at it was touched or \
                 replaced; the restored tree was not placed",
                self.plan.target.display()
            ),
            JsonObject::new(),
        )
    }

    /// What to say of a target that is taken by now.
    pub(super) fn what_appeared(&self) -> &'static str {
        if self.plan.target_state == TargetState::EmptyDir {
            "was an empty folder and is not any more: something was put there"
        } else {
            "appeared"
        }
    }

    /// Step 5 of a restore that attaches no git: the staged tree renamed to
    /// the target, where nothing is replaced but the empty folder of the plan.
    pub(super) fn place_plain(&mut self) -> Result<(), CheckpointError> {
        let target_name = self.target_name()?;
        let (parent, container, sname, spath, identity) = match (&self.parent, &self.staging) {
            (Some(parent), Some(staging)) => (
                parent.try_clone()?,
                staging.container.try_clone()?,
                staging.name.clone(),
                staging.path.clone(),
                self.op.tree_identity.clone().unwrap_or_default(),
            ),
            _ => {
                return Err(refusal(
                    "ws/restore-staging-unavailable",
                    "the staged tree is not held by this run",
                    JsonObject::new(),
                ))
            }
        };
        // Private since it was made, or nothing in it is placed (B5).
        #[cfg(windows)]
        windows::unchanged(&parent, &spath, &container)?;
        self.unshared()?;
        // 5. Place.
        refuse_mounts(&spath)?;
        if identity_of(&container, "tree").as_deref() != Some(identity.as_str()) {
            return Err(refusal(
                "ws/restore-staging-tampered",
                format!(
                    "the staged tree in {} is not the one that was verified; nothing was placed",
                    spath.display()
                ),
                JsonObject::new(),
            ));
        }
        self.still_there(&parent)?;
        let over_empty = self.plan.target_state == TargetState::EmptyDir;
        match target_state(
            &self.store,
            &self.plan.target,
            &self.plan.record.workspace_id,
        ) {
            Ok(TargetState::Absent) => {}
            Ok(TargetState::EmptyDir) if over_empty => {}
            _ => return Err(self.appeared(self.what_appeared())),
        }
        // The placement is recorded in the container before it happens, as
        // the registered path records it (R3.1): a tree found in a container
        // holding the sentinel may have been public, and is never named for
        // removal.
        container.durable_write(SENTINEL, b"placing\n", PublishOptions::DURABLE)?;
        use crate::register::engine::{rename_tree, taken};
        if let Err(err) = rename_tree(&container, &parent, &target_name, over_empty) {
            if taken(&parent, &target_name, over_empty).unwrap_or(true) {
                return Err(self.appeared(self.what_appeared()));
            }
            return Err(refusal(
                "ws/restore-place-failed",
                format!(
                    "could not rename the restored tree to {}: {}{}",
                    self.plan.target.display(),
                    err.message,
                    crate::staging::HELD_OPEN
                ),
                JsonObject::new(),
            ));
        }
        // Placed: from here nothing is abandoned.
        self.staging = None;
        let _ = parent.sync_directory("");
        crash_point("ws-restore:placed-record-unfinished");
        // The sentinel goes only once `placed` is durably recorded
        // (finding 3): a failed record write keeps it, and the error.
        self.op.phase = RESTORE_PLACED.to_string();
        with_reserve(|| self.record_op())?;
        // The container holds only the sentinel now; `rmdir` removes
        // nothing else. One that is not ckpt's alone any more is left.
        if crate::staging::lost(&spath).is_none() {
            let _ = container.remove_entry(SENTINEL);
            drop(container);
            let _ = crate::staging::remove_emptied(&parent, &sname);
        }
        // Placed and recorded, the sentinel and S gone, not yet ready.
        crash_point("ws-restore:staging-cleared");
        Ok(())
    }

    /// Step 7 of a restore that attaches no git: the placed tree checked to
    /// be this restore's, then the ready record. Git is as the plan said:
    /// none, or the files alone, said in words.
    pub(super) fn finish(mut self) -> Result<RestoreReport, CheckpointError> {
        with_reserve(|| self.check_placed())?;
        let git = GitOutcome::from_plan(&self.plan.git.clone());
        self.write_ready(git, Vec::new())
    }

    /// The tree at the target is the one this restore placed (its identity).
    pub(super) fn check_placed(&mut self) -> Result<(), CheckpointError> {
        let target_name = self.target_name()?;
        let parent = match self.parent.take() {
            Some(parent) => parent,
            None => PlatformRootedDir::open(&self.parent_path()?)?,
        };
        if identity_of(&parent, &target_name) != self.op.tree_identity {
            return Err(refusal(
                "ws/restore-place-failed",
                format!(
                    "{} is not the tree this restore placed (its identity changed); nothing \
                     more was done. The record stays `restoring`; look at the directory, then \
                     run {} again",
                    self.plan.target.display(),
                    advice::restore_command(&self.store, &self.plan.record, &["--yes"])
                ),
                JsonObject::new(),
            ));
        }
        // The tree's name is on disk before the record says it is there.
        #[cfg(windows)]
        if !matches!(parent.sync_directory(""), Ok(true)) {
            return Err(refusal(
                "ws/restore-placed-not-durable",
                format!(
                    "the tree is at {} but its folder could not be flushed to the disk",
                    self.plan.target.display()
                ),
                JsonObject::new(),
            ));
        }
        self.parent = Some(parent);
        Ok(())
    }

    /// The ready record, then what the report says. The tree is in its place:
    /// the record gets what is kept back of the time to wait.
    pub(super) fn write_ready(
        self,
        git: GitOutcome,
        git_notes: Vec<String>,
    ) -> Result<RestoreReport, CheckpointError> {
        with_reserve(|| self.write_ready_now(git, git_notes))
    }

    fn write_ready_now(
        self,
        git: GitOutcome,
        mut git_notes: Vec<String>,
    ) -> Result<RestoreReport, CheckpointError> {
        let id = self.id().to_string();
        let op = self.op.clone();
        let head = self.plan.head.clone();
        let store = self.store.clone();
        let git_kind = git.kind.to_string();
        let now = now_iso();
        let record = self.registry.with_store_lock("ws-restore", || {
            let mut record = self
                .registry
                .list()?
                .records
                .into_iter()
                .find(|r| r.workspace_id == id)
                .ok_or_else(|| {
                    refusal(
                        "ws/no-such-workspace",
                        format!("workspace {id} is no longer registered"),
                        JsonObject::new(),
                    )
                })?;
            if record.state != STATE_RESTORING
                || record.restore.as_ref().is_none_or(|r| r.op != op.op)
            {
                return Err(refusal(
                    "ws/busy",
                    "the restore record changed under this run",
                    JsonObject::new(),
                ));
            }
            let publisher = Publisher::open(&store)?;
            HeadStore::new(&publisher).unstamp_workspace_rescue(&head, &id)?;
            let mut done = op.clone();
            // The reclaim it undid stays on the record: its rescue parts
            // are the only pointer to the earlier checkpoints (review F1).
            done.from_reclaim = record.reclaim.clone().or(op.from_reclaim.clone());
            done.phase = RESTORE_DONE.to_string();
            done.restored_at = Some(now.clone());
            done.git = Some(git_kind.clone());
            done.git_temp = None;
            record.state = STATE_READY.to_string();
            record.path = op.target.clone();
            record.name = op.name.clone();
            record.marker_nonce = op.marker_nonce.clone();
            record.released_at = None;
            record.session = None;
            record.reclaim = None;
            record.last_seen_at = now.clone();
            record.restore = Some(done);
            // Git's folder of it is a new one, without an id yet.
            record.worktree = None;
            // What `ws new` left unflushed is not what is there now: a restore
            // writes the whole tree anew and places it only once it is flushed
            // (step 3, [`Run::stage`]), also the one an earlier run placed.
            if let Some(create) = &mut record.create {
                create.tree_synced = create.tree_synced.map(|_| true);
            }
            self.registry.write_locked(&record)?;
            Ok(record)
        })?;
        // Attached: the record is ready, and the lock goes last (review
        // round 8; design step 10). A crash here leaves a ready workspace
        // that the next verb that writes clears.
        if git.kind == "attached" {
            crash_point("ws-restore:ready-lock-unremoved");
            if let GitPlan::Attach(attach) = &self.plan.git {
                git_notes.extend(crate::register::engine::unlock(
                    &attach.common_dir,
                    op.register.as_ref().map_or("", |info| info.wid.as_str()),
                    &format!("ckpt {}", op.marker_nonce),
                ));
            }
        }
        // A container an interrupted attempt left EMPTY (it crashed after
        // its rename) goes: `rmdir` cannot remove content. Anything else is
        // named and left.
        // One that holds only the sentinel of a placement that landed (the
        // tree at the target is this restore's) loses the sentinel first.
        for path in op.staging.iter().chain(&op.staging_left) {
            clear(Path::new(path));
        }
        let mut notes = self.plan.notes.clone();
        notes.extend(git_notes);
        #[cfg(windows)]
        notes.push(windows::private_note(&self.plan.target));
        // An earlier attempt's container is named only as the plan named it
        // (one that may hold a once-placed tree is described there instead).
        let resumed = self.plan.resume.iter();
        let earlier: Vec<&String> = resumed
            .flat_map(|r| r.staging.iter().chain(&r.staging_left))
            .collect();
        let once_public =
            self.plan.resume.as_ref().is_some_and(|op| {
                crate::register::evidence::may_have_been_public(&op.phase, false)
            });
        let once_public = |path: &String| {
            let resumed = self.plan.resume.as_ref();
            once_public
                && resumed
                    .is_some_and(|r| r.staging.contains(path) && attach::is_for(path, &r.target))
        };
        // What another target's attempt left is not in this operation (Windows).
        let elsewhere = self.plan.leftovers.iter();
        let elsewhere = elsewhere
            .filter(|p| cfg!(windows) && !op.staging.contains(p) && !op.staging_left.contains(p));
        let mut leftovers: Vec<String> = Vec::new();
        for path in elsewhere.chain(&op.staging).chain(&op.staging_left) {
            match look(Path::new(path), once_public(path)) {
                Left::Gone => {}
                Left::Removable => {
                    if !earlier.contains(&path) || self.plan.leftovers.contains(path) {
                        leftovers.push(path.clone());
                    }
                }
                Left::Kept(why) => {
                    if !notes.contains(&why) {
                        notes.push(why);
                    }
                }
            }
        }
        notes.extend(leftovers.iter().map(|path| {
            format!(
                "staging left by an earlier attempt is still there: {path}; nothing removes it \
                 for you: {}",
                leftover_advice(path)
            )
        }));
        crate::activity::journal::note(self.registry, &self.plan.target);
        Ok(RestoreReport {
            record,
            resumed: self.plan.resume.is_some(),
            target: self.plan.target.clone(),
            checkpoint: self.plan.checkpoint.clone(),
            files: self.plan.files,
            bytes: self.plan.bytes,
            git,
            leftovers,
            notes,
        })
    }

    /// A failure before anything was placed: remove this run's own staging
    /// through the handle it holds (never across a mount), put the record
    /// back to `reclaimed` and the rescue stamp back on. Returns `err`, with
    /// what could not be undone added.
    pub(super) fn abandon(&mut self, err: CheckpointError) -> CheckpointError {
        let mut left = Left::Gone;
        let mut at = String::new();
        if let (Some(staging), Some(parent)) = (self.staging.take(), self.parent.as_ref()) {
            #[cfg(windows)]
            let private = windows::unchanged(parent, &staging.path, &staging.container);
            #[cfg(not(windows))]
            let private = self.unshared();
            let removed = private
                .and_then(|()| {
                    crate::reclaim::delete::remove_contents(&staging.container, &mut |_| {})
                })
                .and_then(|_| {
                    drop(staging.container);
                    crate::staging::remove_emptied(parent, &staging.name)
                });
            if removed.is_err() {
                at = staging.path.to_string_lossy().into_owned();
                left = look(&staging.path, false);
            }
        }
        let rolled = let_go(self.registry, self.id(), Some(&self.op.op), &err.message);
        let mut message = err.message.clone();
        match left {
            Left::Gone => {}
            Left::Removable => message.push_str(&format!(
                ". The staging directory {at} could not be removed: {}",
                leftover_advice(&at)
            )),
            // The error says it already when it is why the run stopped.
            Left::Kept(_) if message.contains(&at) => {}
            Left::Kept(why) => message.push_str(&format!(". {why}")),
        }
        if rolled.is_err() {
            let retry = advice::restore_command(&self.store, &self.plan.record, &["--yes"]);
            message.push_str(&format!(
                ". The record could not be put back to `reclaimed`; {retry} retries the restore"
            ));
        }
        CheckpointError { message, ..err }
    }
}

const MOVED: &str = "ws/restore-parent-moved";

fn moved(parent: &Path) -> CheckpointError {
    refusal(
        MOVED,
        format!(
            "{} is no longer the directory the restore began in; nothing was placed",
            parent.display()
        ),
        JsonObject::new(),
    )
}

/// The folder `parent`, into which a tree is about to go, is where its path
/// says, with no link on the way, and (on Windows) may still hold a workspace.
pub(super) fn leads_here(parent: &Path) -> Result<(), CheckpointError> {
    let real = checkpoint_fs::ntfs::real_path(parent);
    if !real.is_ok_and(|real| checkpoint_fs::ntfs::same_path(&real, parent)) {
        return Err(moved(parent));
    }
    #[cfg(windows)]
    windows::admitted(parent)?;
    Ok(())
}

/// `err`, which stopped the restore of the workspace `id`, with how to go on
/// when the restore is still under way and the error does not say.
pub(super) fn with_the_way_on(
    registry: &Registry,
    id: &str,
    mut err: CheckpointError,
) -> CheckpointError {
    let under_way = registry
        .resolve_name_or_id(id)
        .ok()
        .filter(|record| record.state == STATE_RESTORING);
    let Some(record) = under_way.filter(|_| !err.message.contains("ckpt ws restore")) else {
        return err;
    };
    if err.code == crate::staging::CHANGED {
        // Every further run meets the same folder.
        err.message = format!(
            "{}. The restore is not finished: {} lets go of it, and leaves that folder as it is",
            err.message.trim_end_matches('.'),
            advice::restore_command(registry.store(), &record, &["--abandon"])
        );
    } else {
        err.message = format!(
            "{}. The restore is not finished: {}",
            err.message.trim_end_matches('.'),
            advice::unfinished_restore(registry.store(), &record)
        );
    }
    err
}

/// Remove the container at `path` if nothing but the sentinel of a placement
/// that is done is left in it, and it is ckpt's alone.
pub(super) fn clear(path: &Path) {
    let (Some(above), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return;
    };
    if crate::staging::lost(path).is_some() {
        return;
    }
    let Ok(parent) = PlatformRootedDir::open(above) else {
        return;
    };
    if matches!(parent.metadata(&format!("{name}/tree")), Ok(None)) {
        let _ = parent.remove_entry(&format!("{name}/{SENTINEL}"));
        let _ = crate::staging::remove_emptied(&parent, name);
    }
}

/// The staged tree is the checkpoint exactly: walked with nothing ignored,
/// every file re-hashed and its mode compared, every link's target compared,
/// nothing missing, nothing extra, nothing unreadable, no protected metadata
/// (a `.git`, a marker, a store) and no mount inside.
fn verify_tree(
    store: &Path,
    tree_path: &Path,
    tree: &PlatformRootedDir,
    manifest: &checkpoint_reconcile::TreeManifest,
    checkpoint: &str,
) -> Result<(), CheckpointError> {
    let bad = |why: String| {
        refusal(
            "ws/restore-verify-failed",
            format!(
                "the staged tree does not match checkpoint {}: {why}. Nothing was placed",
                short(checkpoint)
            ),
            JsonObject::new(),
        )
    };
    let root = lexical_resolve(tree_path);
    let policy = Policy {
        ignore: IgnoreSet::explicit(None, Vec::new()),
        boundary: Boundary::new(&root).with_store_root(lexical_resolve(store)),
    };
    let walked = observe_files(tree, &policy)?;
    if let Some(first) = walked.cannot_tell.first() {
        return Err(bad(format!(
            "{} path(s) could not be read, first {} ({})",
            walked.cannot_tell.len(),
            first.path,
            first.code
        )));
    }
    if let Some(first) = walked.protected.first().or(walked.mounts.first()) {
        return Err(bad(format!("it holds {first}, which no rescue holds")));
    }
    let mut hasher = |paths: &[String]| -> Vec<saved::HashOutcome> {
        checkpoint_capture::stat_cache::hash_files_cached_stamped(
            &root,
            tree,
            paths,
            None,
            ByteBudget::FILES_CONTENT,
            "ws-restore",
            None,
        )
        .into_iter()
        .map(|outcome| outcome.map_err(|err| err.code.to_string()))
        .collect()
    };
    let comparison = saved::compare(&walked.entries, manifest, &policy, &mut hasher);
    if let Some(first) = comparison.unreadable.first() {
        return Err(bad(format!(
            "{} file(s) could not be read back, first {} ({})",
            comparison.unreadable.len(),
            first.path,
            first.code
        )));
    }
    if !comparison.changes.is_empty() {
        let shown: Vec<&str> = comparison
            .changes
            .iter()
            .take(3)
            .map(|(path, _)| path.as_str())
            .collect();
        return Err(bad(format!(
            "{} path(s) differ: {}",
            comparison.changes.len(),
            shown.join(", ")
        )));
    }
    Ok(())
}

/// A mount point inside the staging container is somebody else's data: it is
/// never moved into a workspace.
fn refuse_mounts(container: &Path) -> Result<(), CheckpointError> {
    let findings = crate::reclaim::mounts::scan_tree(container);
    let blockers = findings.blockers(false);
    let Some(first) = blockers.first() else {
        return Ok(());
    };
    Err(refusal(
        if first.cannot_tell {
            first.code
        } else {
            "ws/restore-nested-mount"
        },
        format!(
            "{} The restore stopped before anything was placed",
            first.message
        ),
        JsonObject::new(),
    ))
}
