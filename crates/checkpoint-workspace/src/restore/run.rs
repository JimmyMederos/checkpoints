//! Running a restore: stage the rescue privately, check it, place it, and
//! re-attach git.

use super::*;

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
                if other.path == target || theirs == Some(target.as_str()) || other.name == name {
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
            if let Some(earlier) = &resume {
                op.staging = earlier.staging.clone();
                op.started_at = earlier.started_at.clone();
                op.tree_identity = earlier.tree_identity.clone();
                op.git_temp = earlier.git_temp.clone();
                // An attach the earlier run recorded is not run again (the
                // owner may have staged since); the one rule still checks
                // it by its lock, which stays on until the record is ready.
                if placed {
                    op.git = earlier.git.clone();
                }
                op.phase = if placed {
                    earlier.phase.clone()
                } else {
                    RESTORE_INTENT.to_string()
                };
            } else if let Some(abandoned) = record
                .restore
                .as_ref()
                .filter(|r| r.phase == RESTORE_ABANDONED)
            {
                // Leftovers an abandoned attempt could not remove stay named.
                op.staging = abandoned
                    .staging
                    .iter()
                    .filter(|p| std::fs::symlink_metadata(p).is_ok())
                    .cloned()
                    .collect();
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

    /// Steps 2 to 5.
    pub(super) fn stage_and_place(&mut self) -> Result<(), CheckpointError> {
        let parent_path = self.parent_path()?;
        let target_name = self.target_name()?;
        let parent = PlatformRootedDir::open(&parent_path)?;
        let sname = format!("{STAGING_PREFIX}{}-{}", self.id(), new_hex(4)?);
        let spath = parent_path.join(&sname);
        // Named in the record BEFORE it exists: a crash after the mkdir
        // leaves a container the record still names.
        self.op.staging.push(spath.to_string_lossy().into_owned());
        self.record_op()?;
        let container = parent.create_child_root_exclusive(&sname).map_err(|err| {
            refusal(
                "ws/restore-staging-unavailable",
                format!("cannot create {}: {}", spath.display(), err.message),
                JsonObject::new(),
            )
        })?;
        parent.chmod_dir(&sname, 0o700)?;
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
        let mut fresh = container.create_fresh_tree("tree")?;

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
        // The parent path still leads, with no link on the way, to the
        // directory held since the start: the record will name this path.
        let still = std::fs::canonicalize(&parent_path).ok().as_deref() == Some(&parent_path)
            && PlatformRootedDir::open(&parent_path)
                .map(|p| p.identity() == parent.identity())
                .unwrap_or(false);
        if !still {
            return Err(refusal(
                "ws/restore-parent-moved",
                format!(
                    "{} is no longer the directory the restore began in; nothing was placed",
                    parent_path.display()
                ),
                JsonObject::new(),
            ));
        }
        let appeared = |what: &str| {
            refusal(
                "ws/restore-target-appeared",
                format!(
                    "{} {what} while the restore was being prepared. Nothing at it was \
                     touched or replaced; the restored tree was not placed",
                    self.plan.target.display()
                ),
                JsonObject::new(),
            )
        };
        match target_state(&self.plan.target, &self.plan.record.workspace_id) {
            Ok(TargetState::Absent) => {}
            Ok(TargetState::EmptyDir) => parent
                .remove_empty_dir(&target_name)
                .map_err(|_| appeared("now holds something"))?,
            Ok(TargetState::Placed) | Err(_) => return Err(appeared("appeared")),
        }
        if let Err(err) = container.rename_noreplace_into("tree", &parent, &target_name) {
            return Err(match std::fs::symlink_metadata(&self.plan.target) {
                Ok(_) => appeared("appeared"),
                Err(_) => refusal(
                    "ws/restore-place-failed",
                    format!(
                        "could not rename the restored tree to {}: {}",
                        self.plan.target.display(),
                        err.message
                    ),
                    JsonObject::new(),
                ),
            });
        }
        // Placed: from here nothing is abandoned.
        self.staging = None;
        let _ = parent.sync_directory("");
        crash_point("ws-restore:placed-record-unfinished");
        // The container is empty now; `rmdir` removes nothing else.
        let _ = parent.remove_empty_dir(&sname);
        self.op.phase = RESTORE_PLACED.to_string();
        let _ = self.record_op();
        Ok(())
    }

    /// Steps 6 and 7: git, then the ready record.
    pub(super) fn finish(mut self) -> Result<RestoreReport, CheckpointError> {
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
                     run `ckpt ws restore {} --yes` again",
                    self.plan.target.display(),
                    self.plan.record.name
                ),
                JsonObject::new(),
            ));
        }
        let git_plan = self.plan.git.clone();
        // One ownership rule for the resume (review round 8, shared with `ws
        // new`): the registration is made under the operation's own lock,
        // which stays on until the record says `ready`; a registration that
        // does not carry it, a moved HEAD or another `.git` at the target is
        // not this restore's, and the restore finishes as plain files with
        // git left alone. Never `attached` around one it cannot prove.
        let lock = format!("ckpt {}", self.op.marker_nonce);
        let recorded_common = self
            .plan
            .record
            .reclaim
            .as_ref()
            .and_then(|i| i.git.as_ref())
            .and_then(|g| g.common_dir.clone())
            .map(PathBuf::from);
        let common = match &git_plan {
            GitPlan::Attach(attach) => Some(attach.common_dir.clone()),
            _ => recorded_common,
        };
        let scratch = git::Scratch {
            name: format!("{STAGING_PREFIX}{}-{}-git", self.id(), self.op.op),
            tree: target_name.clone(),
        };
        let scratch_path = self.parent_path()?.join(&scratch.name);
        let scratch_tree = scratch_path.join(&target_name);
        let git = match &git_plan {
            GitPlan::Attach(attach) => {
                let claim = git::Claim {
                    common: &attach.common_dir,
                    target: &self.plan.target,
                    scratch_tree: Some(&scratch_tree),
                    reason: &lock,
                    head: &attach.head,
                    branch: attach.branch.as_deref(),
                };
                match git::verdict(&claim) {
                    git::Verdict::NotOurs(why) => GitOutcome {
                        kind: "files_only",
                        detail: format!(
                            "{why}; ckpt left git as it is, and the files are restored without \
                             it: what is there is yours to keep or drop"
                        ),
                        commands: Vec::new(),
                    },
                    // An earlier run put git back and stopped before the
                    // record: nothing is run again (the owner may have staged
                    // work since, review F3).
                    git::Verdict::Ours(false) if self.op.git.as_deref() == Some("attached") => {
                        GitOutcome {
                            kind: "attached",
                            detail: "registered with the repository again by an earlier run"
                                .to_string(),
                            commands: Vec::new(),
                        }
                    }
                    _ => {
                        let mut attach = attach.clone();
                        attach.lock = Some(lock.clone());
                        let temp = scratch_path.to_string_lossy().into_owned();
                        if self.op.git_temp.as_deref() != Some(temp.as_str())
                            || self.op.phase != RESTORE_ATTACHING
                        {
                            self.op.git_temp = Some(temp);
                            self.op.phase = RESTORE_ATTACHING.to_string();
                            self.record_op()?;
                        }
                        let outcome = git::attach(&attach, &parent, &self.plan.target, &scratch);
                        if outcome.kind == "attached" {
                            // Its lock stays on until the record is ready, so
                            // a resume proves it again whatever this write did.
                            self.op.git = Some("attached".to_string());
                            let _ = self.record_op();
                        } else if outcome.kind == "unanswered"
                            || (outcome.kind == "partial"
                                && !git::locked_by(&attach.common_dir, &lock).is_empty())
                        {
                            // A git step on this restore's own registration
                            // failed part way (a git that died, `repair` that
                            // could not write): the restore stays `restoring`
                            // with its lock, never `ready` around a git that
                            // is half done, and the next run takes it up
                            // where it stopped (review of the hardening,
                            // finding 4). What is not this restore's is
                            // decided by the verdict on that run, before any
                            // git step.
                            return Err(git_unfinished(
                                &self.plan.record.name,
                                outcome.detail.clone(),
                                Vec::new(),
                                "fix what git reported, then",
                            ));
                        }
                        outcome
                    }
                }
            }
            other => GitOutcome::from_plan(other),
        };
        crash_point("ws-restore:git-attached-record-unfinished");
        // Not attached: what this restore made in git is let go of BEFORE
        // the record says ready (review round 9), the one way `ws new` does
        // too: its own lock, its own registration pointed at the tree,
        // nothing else touched, nothing but words printed. A crash in
        // between leaves the record `restoring`, and the rerun finishes.
        let release = |common: &Path| {
            git::release_git(&git::Claim {
                common,
                target: &self.plan.target,
                scratch_tree: Some(&scratch_tree),
                reason: &lock,
                head: "",
                branch: None,
            })
        };
        let (mut git_notes, mut by_hand) = (Vec::new(), Vec::new());
        if git.kind != "attached" {
            if let Some(common) = &common {
                (git_notes, by_hand) = release(common);
            }
        }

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
            self.registry.write_locked(&record)?;
            Ok(record)
        })?;
        // A container an interrupted attempt left EMPTY (it crashed after
        // its rename) goes: `rmdir` cannot remove content. Anything else is
        // named and left.
        for path in &op.staging {
            let _ = std::fs::remove_dir(path);
        }
        let leftovers: Vec<String> = op
            .staging
            .iter()
            .filter(|p| std::fs::symlink_metadata(p).is_ok())
            .cloned()
            .collect();
        let mut notes = self.plan.notes.clone();
        // Attached: the record is ready, and the lock goes last (review
        // round 8). A crash here leaves a ready workspace that the next verb
        // that writes clears.
        if git.kind == "attached" {
            crash_point("ws-restore:ready-lock-unremoved");
            if let Some(common) = &common {
                by_hand = release(common).1;
            }
        }
        notes.extend(git_notes);
        if !by_hand.is_empty() {
            notes.push(format!(
                "ckpt could not remove its own lock from the worktree registration; the next \
                 `ckpt ws run`, `ws release`, `ws reclaim` or `ws new --recycle` of it removes \
                 it, or by hand: `{}`",
                by_hand.join("`; `")
            ));
        }
        if !leftovers.is_empty() {
            notes.push(format!(
                "staging left by an earlier attempt is still there: {}; nothing removes it for \
                 you: look, then `{}`",
                leftovers.join(", "),
                leftover_command(&leftovers[0])
            ));
        }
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
        let mut left: Vec<String> = Vec::new();
        if let (Some(staging), Some(parent)) = (self.staging.take(), self.parent.as_ref()) {
            let removed = crate::reclaim::delete::remove_contents(&staging.container, &mut |_| {})
                .and_then(|_| {
                    drop(staging.container);
                    parent.remove_empty_dir(&staging.name)
                });
            if removed.is_err() {
                left.push(staging.path.to_string_lossy().into_owned());
            }
        }
        let rolled = let_go(self.registry, self.id(), Some(&self.op.op), &err.message);
        let mut message = err.message.clone();
        if !left.is_empty() {
            message.push_str(&format!(
                ". The staging directory {} could not be removed: look, then `{}`",
                left.join(", "),
                leftover_command(&left[0])
            ));
        }
        if rolled.is_err() {
            message.push_str(
                ". The record could not be put back to `reclaimed`; `ckpt ws restore --yes` \
                 retries the restore",
            );
        }
        CheckpointError { message, ..err }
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

/// The refusal of a restore whose git step cannot finish safely: the record
/// stays `restoring` (the tree is in place and kept), with the commands.
fn git_unfinished(name: &str, why: String, commands: Vec<String>, then: &str) -> CheckpointError {
    refusal(
        "ws/restore-git-unfinished",
        format!(
            "the files are in place, but {why}. The workspace stays `restoring`: {then} `ckpt ws \
             restore {name} --yes` again.{}",
            if commands.is_empty() {
                String::new()
            } else {
                format!(" By hand: `{}`", commands.join("`; `"))
            }
        ),
        JsonObject::from([(
            "commands",
            JsonValue::Array(
                commands
                    .iter()
                    .map(|c| JsonValue::from(c.as_str()))
                    .collect(),
            ),
        )]),
    )
}
