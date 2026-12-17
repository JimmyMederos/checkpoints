//! Steps 3 and 4: stage the files to write, and clear what the new commit
//! does not keep.

use super::*;

impl Run<'_> {
    /// Remove this run's staging container (only while nothing has been placed
    /// from it: the record is before `placing`). One that holds anything but
    /// what ckpt staged is refused ([`NOT_STAGED`]) and left as it is.
    pub(super) fn remove_staging(&self) -> Result<bool, CheckpointError> {
        let phase = self.info().phase.as_str();
        if phase != RECYCLE_INTENT && phase != RECYCLE_CLEARING {
            return Err(fail(
                "ws/recycle-staging-refused",
                format!("the recycle is in phase {phase}: its staging directory is not removed"),
            ));
        }
        let Some(staged) = self.look_at_staging()? else {
            return Ok(false);
        };
        if !staged.others.is_empty() {
            return Err(fail(
                NOT_STAGED,
                format!(
                    "{}. Nothing in it was used or removed",
                    self.holds_others(&staged)
                ),
            ));
        }
        staged.empty()?;
        drop(staged);
        let parent = PlatformRootedDir::open(&self.parent_path())?;
        staging::remove_emptied(&parent, &self.staging_name())?;
        let _ = parent.sync_directory("");
        Ok(true)
    }

    /// Say what in the staging folder is not shown to be ckpt's.
    fn holds_others(&self, staged: &Staged) -> String {
        format!(
            "{} holds files that ckpt did not put there, or that were changed since ({})",
            self.parent_path().join(self.staging_name()).display(),
            crate::create::some(&staged.others)
        )
    }

    /// [`Self::remove_staging`], and why the folder stays if it does.
    pub(super) fn staging_that_stays(&self) -> Option<String> {
        let err = self.remove_staging().err()?;
        let at = self.parent_path().join(self.staging_name());
        Some(match err.code {
            staging::CHANGED | NOT_STAGED => err.message,
            _ => format!("{} could not be removed: {}", at.display(), err.message),
        })
    }

    /// What an earlier run staged goes, before the tree is proven again: what it
    /// can have been follows from the rescue that run had.
    pub(super) fn clear_staging(&mut self) -> Result<(), CheckpointError> {
        let removed = self.remove_staging();
        if removed.map_err(|err| self.staging_is_not_ours(err))? {
            self.notes
                .push("removed the staging directory an earlier run left".to_string());
        }
        Ok(())
    }

    /// Write every file of `diff.write` into a fresh private container.
    pub(super) fn stage(&mut self, diff: &Diff) -> Result<(), CheckpointError> {
        let t = Instant::now();
        self.clear_staging()?;
        let parent_path = self.parent_path();
        let parent = PlatformRootedDir::open(&parent_path)?;
        let name = self.staging_name();
        if name.is_empty() {
            return Err(fail(
                "ws/recycle-staging",
                "the record names no staging directory of this recycle beside the tree",
            ));
        }
        let container = parent.create_private_child_root(&name).map_err(|err| {
            fail(
                "ws/recycle-staging",
                format!(
                    "cannot create {}: {}",
                    parent_path.join(&name).display(),
                    err.message
                ),
            )
        })?;
        parent.chmod_dir(&name, 0o700)?;
        if container.identity().device != parent.identity().device {
            return Err(fail(
                "ws/recycle-staging",
                "the staging directory is on another volume than the tree",
            ));
        }
        self.write_staged(&container, FILES, &diff.write)?;
        self.timings.push(("stage", ms(t)));
        Ok(())
    }

    /// What to say about a staging directory left behind. Its removal is
    /// advised only when everything in it was just shown to be ckpt's: copies of
    /// files that the store holds (review round 4, finding 1). Anything else is
    /// named, never offered for deletion.
    pub(super) fn staging_left_note(&self) -> String {
        // A record whose staging name is not of this module's form beside
        // the tree names nothing to remove (review round 5, finding 5d).
        if self.staging_name().is_empty() {
            return format!(
                "the staging directory the record names ({}) is not one of this recycle's \
                 beside the tree; it is left alone",
                self.info().staging
            );
        }
        let path = self.parent_path().join(self.staging_name());
        match self.look_at_staging() {
            Ok(None) => format!("{} is gone", path.display()),
            Ok(Some(staged)) if staged.others.is_empty() => format!(
                "{} holds only copies of the new commit's files (each was read and checked \
                 against the commit just now; the store holds them all): {} removes it",
                path.display(),
                advice::code(&advice::remove_folder(&path.to_string_lossy()))
            ),
            Ok(Some(staged)) => format!(
                "{}. It was left there; look at them before you remove it",
                self.holds_others(&staged)
            ),
            Err(err) => format!(
                "{} was left as it is ({}): look at what is in it before you remove it",
                path.display(),
                err.message.trim_end_matches('.')
            ),
        }
    }

    /// Write `entries` into a fresh directory `dir` of the staging
    /// container, by `ws new`'s writer, every blob checked against the git
    /// id the commit names for its path. NOT synced: staged files are
    /// copies the store holds, so a run that finds one missing, torn or
    /// wrong writes it again before it places anything (see
    /// [`Self::place`]); only ckpt's records and the tree's directories are
    /// synced (H151).
    pub(super) fn write_staged(
        &self,
        container: &PlatformRootedDir,
        dir: &str,
        entries: &[ManifestEntry],
    ) -> Result<(), CheckpointError> {
        let mut fresh = container.create_fresh_workspace_tree(dir)?;
        let sub = TreeManifest::new(
            self.checkout.root_id().map(str::to_string),
            Vec::new(),
            None,
            entries.to_vec(),
        )?;
        let paths: HashSet<&str> = entries.iter().map(|e| e.path()).collect();
        let sub_tree = GitTree {
            commit: self.git_tree.commit,
            tree: self.git_tree.tree,
            rows: self
                .git_tree
                .rows
                .iter()
                .filter(|r| paths.contains(r.path.as_str()))
                .cloned()
                .collect(),
            gitlinks: Vec::new(),
            gitlink_oids: Vec::new(),
            attributes: Vec::new(),
        };
        let reader = StoreReader::new(&self.store);
        let rplan = fresh_plan(&sub, fresh.name_semantics())?;
        // Real modification times: a rewritten file must look changed to a
        // build tool (H147 pins only a fresh tree's). See [`Run::freshen`].
        let options = FreshOptions {
            durability: Durability::Recreatable,
            threads: self.threads,
            ..FreshOptions::default()
        };
        let checked = crate::create::GitChecked::new(&reader.blobs, &sub_tree, &sub)?;
        let written = write_fresh_tree(&mut fresh, &rplan, &checked, &options, false)?;
        if let Some((path, _)) = written.inert.first() {
            return Err(fail(
                "ws/recycle-staging",
                format!("{path} lies inside a protected boundary and was not written"),
            ));
        }
        drop(fresh.finish());
        Ok(())
    }

    /// Is the entry at `rel` (in `dir`) exactly `want`, and a file of its own:
    /// its kind, its permission bits, its bytes or link target? Returns the inode
    /// and mtime it was judged with.
    pub(super) fn staged_is(
        dir: &PlatformRootedDir,
        rel: &str,
        want: &ManifestEntry,
    ) -> Option<StagedId> {
        let (meta, id) = stat_at(dir, rel).ok()??;
        // ckpt stages none like that, and it could not be flushed.
        #[cfg(windows)]
        if windows::is_read_only(dir, rel).ok()? {
            return None;
        }
        match want {
            ManifestEntry::File {
                hash: Some(hash),
                size,
                mode,
                ..
            } => {
                if meta.kind != EntryKind::File
                    || !mode_is(meta.mode, *mode)
                    || size.is_some_and(|n| n != meta.len)
                    || !staged::is_single(dir, rel)
                {
                    return None;
                }
                let budget = checkpoint_fs::ByteBudget {
                    role: "recycle-staged",
                    bytes: u64::MAX / 2,
                };
                let (_, got) = dir.hash_file_streaming(rel, budget).ok()??;
                let (_, after) = stat_at(dir, rel).ok()??;
                (got == *hash && after == id).then_some(id)
            }
            ManifestEntry::Link { target, .. } => {
                let now = dir.symlink_target(rel).ok()??;
                (meta.kind == EntryKind::Symlink && now == *target).then_some((None, id.1, None))
            }
            _ => None,
        }
    }

    // ---- clearing ----------------------------------------------------

    /// What the clearing goes by, and the last look asks about before it (W60):
    /// the proof, and what `diff` removes and keeps.
    pub(super) fn known(&self, diff: &Diff) -> crate::reclaim::delete::Known {
        let proof = self.proof.as_ref().expect("proven before the clearing");
        let hashes: HashMap<String, String> = proof
            .manifest
            .entries()
            .iter()
            .filter_map(|e| match e {
                ManifestEntry::File {
                    path,
                    hash: Some(hash),
                    ..
                } => Some((path.clone(), hash.clone())),
                _ => None,
            })
            .collect();
        let known = crate::reclaim::delete::Known::from_walk(&proof.walked, &hashes);
        let (remove, keep_dirs) = (diff.remove.clone(), diff.keep_dirs.clone());
        known.selected(remove, keep_dirs, &self.policy.ignore)
    }

    pub(super) fn clear(&mut self, diff: &Diff) -> Result<(), CheckpointError> {
        let t = Instant::now();
        let known = self.known(diff);
        let tree = self.open_tree()?;
        let removed = crate::reclaim::delete::remove_known(&tree, &known, &mut |n| {
            if n == 1 {
                crash_point("ws-recycle:mid-clear");
            }
        });
        // Every directory a removal touched is synced, in every mode, before
        // the next phase is recorded: an unlink a power loss undid would
        // otherwise come back under a record that says it is gone.
        let synced = sync_dirs(&tree, diff.remove.iter().map(String::as_str));
        let removed = removed.map_err(|err| self.stopped(err))?;
        synced?;
        self.counts.removed += removed.files + removed.dirs;
        self.timings.push(("clear", ms(t)));
        Ok(())
    }

    /// A stop in the middle: say exactly what is where.
    pub(super) fn stopped(&self, err: CheckpointError) -> CheckpointError {
        let name = &self.new.name;
        let (go_on, let_go) = (self.command("--continue"), self.command("--abandon"));
        let code = if err.code == "ws/changed-after-verify" {
            "ws/recycle-changed-after-proof"
        } else {
            err.code
        };
        refusal(
            code,
            format!(
                "{}. The recycle of {} into `{name}` stopped here, at phase {}: nothing that \
                 is not proven saved was removed, and the file named is kept as it is. The \
                 previous agent's work is in rescue {} ({let_go} keeps it restorable). Move what \
                 you want to keep out of the tree, then {go_on} (before files are placed, it saves \
                 anything new into the rescue first)",
                err.message,
                self.tree_path.display(),
                self.info().phase,
                self.info().rescue_tip().map_or("?", short),
            ),
            JsonObject::from([(
                "path",
                err.detail.get("path").cloned().unwrap_or(JsonValue::Null),
            )]),
        )
    }

    // ---- placing -----------------------------------------------------
}
