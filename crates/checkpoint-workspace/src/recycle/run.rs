//! The recycle run's bookkeeping, phase records, and the driver that
//! takes it from the proof to the marked tree.

use super::*;

impl Run<'_> {
    pub(super) fn info(&self) -> &RecycleInfo {
        self.old
            .recycle
            .as_ref()
            .expect("a recycling record carries its recycle object")
    }

    pub(super) fn parent_path(&self) -> PathBuf {
        self.tree_path
            .parent()
            .unwrap_or(&self.tree_path)
            .to_path_buf()
    }

    pub(super) fn tree_name(&self) -> String {
        self.tree_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// The staging container's name in the tree's parent. Only a name of
    /// this module's own form is ever used (a record that names anything
    /// else, the tree itself say, names no staging: nothing is removed).
    pub(super) fn staging_name(&self) -> String {
        let name = Path::new(&self.info().staging)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let ours = name.starts_with(STAGING_PREFIX)
            && Path::new(&self.info().staging).parent() == Some(self.parent_path().as_path())
            && name != self.tree_name();
        if ours {
            name
        } else {
            String::new()
        }
    }

    /// `ws new` of the workspace this run makes, with `flag`, as a command
    /// between backticks.
    pub(super) fn command(&self, flag: &str) -> String {
        advice::new_command(&self.store, &self.new.name, flag)
    }

    /// What to do once the owner has put right what stopped the run. One that has
    /// changed nothing yet is undone, so there is nothing to go on with.
    pub(super) fn then_again(&self) -> String {
        if self.info().phase == RECYCLE_INTENT {
            "run the recycle again".to_string()
        } else {
            self.command("--continue")
        }
    }

    pub(super) fn head(&self) -> String {
        crate::reclaim::head_name(&self.old.workspace_id).to_string()
    }

    /// The tree, opened, and refused unless it is the directory the recycle
    /// began on.
    pub(super) fn open_tree(&self) -> Result<PlatformRootedDir, CheckpointError> {
        let tree = PlatformRootedDir::open(&self.tree_path)?;
        let now = crate::reclaim::identity_text(tree.identity());
        let want = &self.info().dir_identity;
        if &now != want {
            return Err(fail(
                "ws/recycle-tree-changed",
                format!(
                    "{} is not the directory this recycle began on (it was replaced); nothing \
                     more was changed",
                    self.tree_path.display()
                ),
            ));
        }
        Ok(tree)
    }

    /// Write the old record's recycle object (under the store lock, only
    /// while it is still this operation's).
    pub(super) fn update_old(
        &mut self,
        f: impl Fn(&mut Record) -> Result<(), CheckpointError>,
    ) -> Result<(), CheckpointError> {
        let op = self.info().op.clone();
        let (record, ()) = self
            .registry
            .update("ws-recycle", &self.old.workspace_id, |r| {
                if r.state != STATE_RECYCLING || r.recycle.as_ref().map(|i| &i.op) != Some(&op) {
                    return Err(fail(
                        "ws/busy",
                        "the recycling record changed under this run; nothing more was done",
                    ));
                }
                f(r)
            })?;
        self.old = record;
        Ok(())
    }

    pub(super) fn set_phase(&mut self, phase: &str) -> Result<(), CheckpointError> {
        let phase = phase.to_string();
        let counts = self.counts;
        self.update_old(|r| {
            if let Some(info) = r.recycle.as_mut() {
                info.phase = phase.clone();
                info.removed = counts.removed;
                info.written = counts.written;
                info.kept = counts.kept;
            }
            Ok(())
        })
    }

    /// Record, before they are staged, the files that `diff` writes anew for
    /// another name they have: whatever comes of that name, their staged
    /// copies are ckpt's, and placed ones are new (W59, W62). A run that went
    /// on adds to them, and takes none away: what was staged stays ckpt's.
    pub(super) fn record_anew(&mut self, diff: &Diff) -> Result<(), CheckpointError> {
        let had = &self.info().rewritten;
        let more: Vec<String> = diff
            .anew
            .iter()
            .filter(|p| !had.contains(p))
            .cloned()
            .collect();
        if more.is_empty() {
            return Ok(()); // As almost always: nothing has another name.
        }
        self.update_old(|r| {
            if let Some(info) = r.recycle.as_mut() {
                info.rewritten.extend(more.iter().cloned());
            }
            Ok(())
        })
    }

    // ---- the proof ---------------------------------------------------

    /// Record how far switching git got (before the step it names).
    pub(super) fn set_git_step(&mut self, step: &str) -> Result<(), CheckpointError> {
        let step = step.to_string();
        self.update_old(|r| {
            if let Some(info) = r.recycle.as_mut() {
                info.git_step = Some(step.clone());
            }
            Ok(())
        })
    }

    /// The tree's marker names the new workspace (the last change to it).
    pub(super) fn mark(&self) -> Result<(), CheckpointError> {
        let tree = self.open_tree()?;
        let bytes = self
            .registry
            .marker_bytes(&self.new.workspace_id, &self.info().marker_nonce)?;
        #[cfg(windows)]
        windows::give_way(&tree, MARKER_FILE)?;
        tree.durable_write(MARKER_FILE, &bytes, PublishOptions::DURABLE)?;
        Ok(())
    }

    pub(super) fn marked(&self) -> bool {
        PlatformRootedDir::open(&self.tree_path)
            .ok()
            .and_then(|t| read_marker_at(&t).ok().flatten())
            .is_some_and(|m| {
                m.workspace_id == self.new.workspace_id
                    && self
                        .old
                        .recycle
                        .as_ref()
                        .is_some_and(|i| i.marker_nonce == m.marker_nonce)
            })
    }

    /// The old record becomes `recycled` (its rescue stamped first, as a
    /// reclaimed one's), then the new one `ready`: in that order, each
    /// durable before the next, under one store lock.
    pub(super) fn finish(&mut self) -> Result<(), CheckpointError> {
        let head = self.head();
        let old_id = self.old.workspace_id.clone();
        let recycling = self.old.state == STATE_RECYCLING;
        let store = self.store.clone();
        let counts = self.counts;
        let old_op = self.info().op.clone();
        let new_op = self
            .new
            .create
            .as_ref()
            .map(|c| c.op.clone())
            .unwrap_or_default();
        let policy = crate::policy::effective_hash(&self.tree_path, &self.store);
        let registry = self.registry;
        let new_id = self.new.workspace_id.clone();
        // The old record as written, even when the new one's update fails.
        let mut old = None;
        let written = registry.with_store_lock("ws-recycle", || {
            if recycling {
                let publisher = Publisher::open(&store)?;
                HeadStore::new(&publisher).stamp_workspace_rescue(&head, &old_id)?;
                crash_point("ws-recycle:rescue-stamped-records-unfinished");
                let now = now_iso();
                let (record, ()) = registry.update_locked("ws-recycle", &old_id, |r| {
                    if r.state != STATE_RECYCLING
                        || r.recycle.as_ref().map(|i| &i.op) != Some(&old_op)
                    {
                        return Err(fail(
                            "ws/busy",
                            "the recycling record changed under this run",
                        ));
                    }
                    let info = r.recycle.as_mut().expect("checked above");
                    info.phase = RECYCLE_DONE.to_string();
                    info.finished_at = Some(now.clone());
                    info.removed = counts.removed.max(info.removed);
                    info.written = counts.written.max(info.written);
                    info.kept = counts.kept.max(info.kept);
                    r.reclaim = Some(reclaim_info(info, &store, &now, &r.path));
                    r.rescue_head = Some(head.clone());
                    r.state = STATE_RECYCLED.to_string();
                    r.session = None;
                    r.last_seen_at = now.clone();
                    Ok(())
                })?;
                old = Some(record);
            }
            crash_point("ws-recycle:old-recycled-new-unready");
            let now = now_iso();
            let (new, ()) = registry.update_locked("ws-recycle", &new_id, |r| {
                if r.state != STATE_CREATING || r.create.as_ref().map(|c| &c.op) != Some(&new_op) {
                    return Err(fail(
                        "ws/busy",
                        "the new workspace's record changed under this run",
                    ));
                }
                r.state = STATE_READY.to_string();
                r.policy_hash = policy.clone();
                r.last_seen_at = now.clone();
                if let Some(c) = r.create.as_mut() {
                    c.phase = CREATE_DONE.to_string();
                    c.finished_at = Some(now.clone());
                    c.staging = None;
                }
                Ok(())
            })?;
            Ok(new)
        });
        if let Some(old) = old {
            self.old = old;
        }
        self.new = written?;
        Ok(())
    }

    /// From the recorded phase to the end.
    pub(super) fn drive(&mut self, resumed: bool) -> Result<GitOutcome, CheckpointError> {
        let mut phase = self.info().phase.clone();
        let mut scanned = false;
        if phase == RECYCLE_INTENT || phase == RECYCLE_CLEARING {
            if resumed {
                staged_check(&self.tree_path)?;
                // As a first run's plan does, before a rescue is written.
                last_holders_check(&self.tree_path, self.sudo_scan)?;
                if phase == RECYCLE_INTENT {
                    self.clear_staging()?;
                    self.prove_intent_again()?;
                } else {
                    self.prove_resumed()?;
                }
            }
            let diff = match self.judged.take() {
                Some(diff) if !resumed => diff,
                _ => self.diff()?,
            };
            self.record_anew(&diff)?;
            self.stage(&diff)?;
            if phase == RECYCLE_INTENT {
                crash_point("ws-recycle:staged-tree-untouched");
            }
            checkpoint_store::seam::pause_point("ws-recycle:staged-before-last-checks");
            // The last things before the first removal, on a first run and a
            // resumed one alike (review round 3, findings 5 and 11): every
            // check that could refuse later (git, the new branch, locks, the
            // carried roots) and the holder scan. A refusal here comes while
            // the record is still before the clearing, so it is undone as
            // every earlier refusal is.
            self.before_clearing()?;
            let t = Instant::now();
            last_holders_check(&self.tree_path, self.sudo_scan)?;
            self.timings.push(("holders", ms(t)));
            self.time_the_placing()?;
            #[cfg(windows)]
            self.refuse_losses_now(&diff)?;
            scanned = true;
            if phase == RECYCLE_INTENT {
                // From this record on, files may have been removed.
                self.set_phase(RECYCLE_CLEARING)?;
                crash_point("ws-recycle:clearing-recorded");
            }
            self.clear(&diff)?;
            self.counts.kept = diff.keep.len() as u64;
            self.counts.written = 0;
            self.set_phase(RECYCLE_PLACING)?;
            crash_point("ws-recycle:cleared-unplaced");
            phase = RECYCLE_PLACING.to_string();
        }
        if phase == RECYCLE_PLACING || phase == RECYCLE_ATTACHING {
            // A resume past the clearing touches the tree again (placing,
            // the index, HEAD): nothing may be using it (review round 4,
            // finding 5a). A refusal changes nothing; the record stays.
            if resumed && !scanned {
                let t = Instant::now();
                last_holders_check(&self.tree_path, self.sudo_scan).map_err(|err| {
                    refusal(
                        err.code,
                        format!(
                            "{}. Nothing more was changed; the recycle is part way (files were \
                             removed), so once that is resolved {}",
                            err.message.trim_end_matches('.'),
                            self.command("--continue")
                        ),
                        err.detail.clone(),
                    )
                })?;
                self.timings.push(("holders", ms(t)));
                self.time_the_placing()?;
            }
            // A file a power loss sent back to the staging directory is
            // placed again, whatever phase the record says.
            self.place()?;
            if phase == RECYCLE_PLACING {
                self.set_phase(RECYCLE_ATTACHING)?;
                crash_point("ws-recycle:placed-git-unswitched");
            }
        }
        let git = if self.marked() {
            GitOutcome {
                kind: "attached",
                detail: "git was switched by an earlier run".to_string(),
                commands: Vec::new(),
            }
        } else {
            self.renew_worktree_config()?;
            crash_point("ws-recycle:config-renewed");
            let entries = self.verify()?;
            let git = self.switch_git(&entries)?;
            crash_point("ws-recycle:switched-unmarked");
            self.mark()?;
            git
        };
        crash_point("ws-recycle:marked-records-unfinished");
        self.finish()?;
        self.ready();
        Ok(git)
    }

    /// The workspace is ready. What Windows asks of a verb that makes one ready:
    /// a sample for the age of the tree (DESIGN B8), and a word about who may
    /// use it.
    pub(super) fn ready(&mut self) {
        crate::activity::journal::note(self.registry, &self.tree_path);
        #[cfg(windows)]
        if let Some(note) = windows::access_note(&self.tree_path) {
            self.notes.push(note);
        }
    }

    /// A resumed run whose tree was never touched: prove it again (a change
    /// since is simply part of the new rescue, which replaces the recorded
    /// one: nothing was removed yet).
    pub(super) fn prove_intent_again(&mut self) -> Result<(), CheckpointError> {
        self.prove_whole()?;
        let tip = self.proof.as_ref().expect("just proven").tip.clone();
        let totals = crate::reclaim::totals_of(&self.proof.as_ref().expect("just proven").manifest);
        self.update_old(|r| {
            if let Some(info) = r.recycle.as_mut() {
                info.rescue_checkpoints = vec![tip.clone()];
                info.saved_files = totals.0;
                info.saved_bytes = totals.1;
            }
            Ok(())
        })
    }
}
