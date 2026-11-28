//! Steps 3 and 4: stage the files to write, and clear what the new commit
//! does not keep.

use super::*;

impl Run<'_> {
    /// Remove this run's staging container, which only ever holds files
    /// never public (only while nothing has been placed from it: the record
    /// is before `placing`).
    pub(super) fn remove_staging(&self) -> Result<bool, CheckpointError> {
        let phase = self.info().phase.as_str();
        if phase != RECYCLE_INTENT && phase != RECYCLE_CLEARING {
            return Err(fail(
                "ws/recycle-staging-refused",
                format!("the recycle is in phase {phase}: its staging directory is not removed"),
            ));
        }
        let parent = PlatformRootedDir::open(&self.parent_path())?;
        let name = self.staging_name();
        if name.is_empty() || parent.metadata(&name)?.is_none() {
            return Ok(false);
        }
        let container = parent.open_child_root(&name)?;
        crate::reclaim::delete::remove_contents(&container, &mut |_| {})?;
        drop(container);
        parent.remove_empty_dir(&name)?;
        let _ = parent.sync_directory("");
        Ok(true)
    }

    /// Write every file of `diff.write` into a fresh private container.
    pub(super) fn stage(&mut self, diff: &Diff) -> Result<(), CheckpointError> {
        let t = Instant::now();
        if self.remove_staging()? {
            self.notes
                .push("removed the staging directory an earlier run left".to_string());
        }
        let parent_path = self.parent_path();
        let parent = PlatformRootedDir::open(&parent_path)?;
        let name = self.staging_name();
        if name.is_empty() {
            return Err(fail(
                "ws/recycle-staging",
                "the record names no staging directory of this recycle beside the tree",
            ));
        }
        let container = parent.create_child_root_exclusive(&name).map_err(|err| {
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
        self.write_staged(&container, "files", &diff.write)?;
        self.timings.push(("stage", ms(t)));
        Ok(())
    }

    /// What to say about a staging directory left behind. Its removal is
    /// advised only when every file in it was just read and found to be a
    /// copy of the commit's file at its path (which the store holds): ckpt
    /// writes nothing else there, and checks rather than trusts that
    /// (review round 4, finding 1). Anything else is named, never offered
    /// for deletion.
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
        let copies = self.staging_holds_only_copies();
        if copies {
            format!(
                "{} holds only copies of the new commit's files (each was read and checked \
                 against the commit just now; the store holds them all): `rm -rf -- {}` removes \
                 it",
                path.display(),
                q(&path.to_string_lossy())
            )
        } else {
            format!(
                "{} holds files that are not, or could not be shown to be, copies of the new \
                 commit's; look at them before you remove it",
                path.display()
            )
        }
    }

    /// Every file of the staging directory is a copy of the commit's entry
    /// at its path (`files/<path>` or `refill-*/<path>`), bytes, bits and
    /// link targets; nothing else is there.
    pub(super) fn staging_holds_only_copies(&self) -> bool {
        let Ok(parent) = PlatformRootedDir::open(&self.parent_path()) else {
            return false;
        };
        let Ok(container) = parent.open_child_root(&self.staging_name()) else {
            return false;
        };
        let want: HashMap<&str, &ManifestEntry> = self
            .checkout
            .entries()
            .iter()
            .map(|e| (e.path(), e))
            .collect();
        let mut listed: Vec<(String, bool)> = Vec::new();
        if list_files(&container, "", &mut listed).is_err() {
            return false;
        }
        listed.iter().filter(|(_, is_dir)| !is_dir).all(|(rel, _)| {
            let Some((top, inner)) = rel.split_once('/') else {
                return false;
            };
            (top == "files" || top.starts_with("refill-"))
                && want
                    .get(inner)
                    .is_some_and(|entry| Self::staged_is(&container, rel, entry).is_some())
        })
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
        let mut fresh = container.create_fresh_tree(dir)?;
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
        // build tool (H147 pins only a fresh tree's).
        let options = FreshOptions {
            durability: Durability::Recreatable,
            threads: self.threads,
            mtime: None,
            ..FreshOptions::default()
        };
        // The checkout manifest is the checkpoint's own, read from the
        // store, not a cache entry bound to this tree: every blob is hashed
        // as a git blob too (H146, H152).
        let checked = crate::create::GitChecked::new(
            &reader.blobs,
            &sub_tree,
            &sub,
            crate::create::BlobCheck::Rehash,
        )?;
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

    /// Is the staged entry at `rel` (in `dir`) exactly `want`: its kind, its
    /// permission bits, its bytes or link target? Returns the inode and
    /// mtime it was judged with.
    pub(super) fn staged_is(
        dir: &PlatformRootedDir,
        rel: &str,
        want: &ManifestEntry,
    ) -> Option<StagedId> {
        let meta = dir.metadata(rel).ok()??;
        match want {
            ManifestEntry::File {
                hash: Some(hash),
                size,
                mode,
                ..
            } => {
                let mode_ok =
                    mode.is_none_or(|m| meta.mode.is_some_and(|got| got & 0o7777 == m & 0o7777));
                if meta.kind != EntryKind::File || !mode_ok || size.is_some_and(|n| n != meta.len) {
                    return None;
                }
                let budget = checkpoint_fs::ByteBudget {
                    role: "recycle-staged",
                    bytes: u64::MAX / 2,
                };
                let facts = meta.facts?;
                let (_, got) = dir.hash_file_streaming(rel, budget).ok()??;
                let after = dir.metadata(rel).ok()??.facts?;
                (got == *hash
                    && after.inode == facts.inode
                    && after.mtime_ns == facts.mtime_ns
                    && after.ctime_ns == facts.ctime_ns)
                    .then_some((facts.inode, facts.mtime_ns, facts.ctime_ns))
            }
            ManifestEntry::Link { target, .. } => {
                let now = dir.symlink_target(rel).ok()??;
                (meta.kind == EntryKind::Symlink && now == *target).then_some((
                    None,
                    meta.facts.map_or(0, |f| f.mtime_ns),
                    None,
                ))
            }
            _ => None,
        }
    }

    // ---- clearing ----------------------------------------------------

    pub(super) fn clear(&mut self, diff: &Diff) -> Result<(), CheckpointError> {
        let t = Instant::now();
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
        let known = crate::reclaim::delete::Known::from_walk(&proof.walked, &hashes)
            .selected(diff.remove.clone(), diff.keep_dirs.clone());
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
                 previous agent's work is in rescue {} (`ckpt ws new {name} --abandon` keeps \
                 it restorable). Move what you want to keep out of the tree, then `ckpt ws new \
                 {name} --continue` (before files are placed, it saves anything new into the \
                 rescue first)",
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
