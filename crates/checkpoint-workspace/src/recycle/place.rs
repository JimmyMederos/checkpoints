//! Step 5: place the staged files into the tree, and make them durable.

use super::*;

impl Run<'_> {
    /// Move every staged file into the tree, without replacing anything.
    pub(super) fn place(&mut self) -> Result<(), CheckpointError> {
        let t = Instant::now();
        let parent = PlatformRootedDir::open(&self.parent_path())?;
        let tree = self.open_tree()?;
        let sname = self.staging_name();
        let tname = self.tree_name();
        if sname.is_empty() {
            return Err(fail(
                "ws/recycle-staging",
                "the record names no staging directory of this recycle beside the tree",
            ));
        }
        // The name the renames go through must lead to the tree this
        // recycle began on (looked at again after them).
        let want = self.info().dir_identity.clone();
        let same_tree = |parent: &PlatformRootedDir| {
            parent
                .open_child_root(&tname)
                .map(|t| crate::reclaim::identity_text(t.identity()))
                .ok()
                == Some(want.clone())
        };
        if !same_tree(&parent) {
            return Err(fail(
                "ws/recycle-tree-changed",
                format!(
                    "{} no longer leads to the tree this recycle began on; nothing was placed",
                    self.tree_path.display()
                ),
            ));
        }
        // What is left to place: every entry of the commit the tree does not
        // hold (the clearing removed every other version of these paths).
        let need: Vec<ManifestEntry> = self
            .checkout
            .entries()
            .iter()
            .filter(|e| matches!(tree.metadata(e.path()), Ok(None) | Err(_)))
            .cloned()
            .collect();
        // The staged copies were never synced: each is checked (kind, bits,
        // bytes) before it may be placed, and any that is missing, torn or
        // wrong is written again from the store first. Nothing unverified
        // reaches the tree.
        let container = match parent.metadata(&sname)? {
            Some(_) => {
                let found = staging::reopen(&parent, &self.parent_path(), &sname);
                found.map_err(|err| self.staging_is_not_ours(err))?
            }
            None if need.is_empty() => {
                return self.finish_place(&parent, &tree, &sname, &same_tree, BTreeSet::new(), t)
            }
            None => {
                let made = parent.create_private_child_root(&sname)?;
                parent.chmod_dir(&sname, 0o700)?;
                made
            }
        };
        let files_dir = match container.metadata("files")? {
            Some(meta) if meta.kind == EntryKind::Dir => Some(container.open_child_root("files")?),
            _ => None,
        };
        #[cfg(windows)]
        if let Some(files) = &files_dir {
            self.freshen(files, &need)?;
        }
        let mut sources: Vec<(ManifestEntry, String, StagedId)> = Vec::new();
        let mut redo: Vec<ManifestEntry> = Vec::new();
        for entry in need {
            match files_dir
                .as_ref()
                .and_then(|d| Self::staged_is(d, entry.path(), &entry))
            {
                Some(id) => sources.push((entry, "files".to_string(), id)),
                None => redo.push(entry),
            }
        }
        if !redo.is_empty() {
            // A bad copy is this run's own private bytes, never public: it
            // goes, one entry at a time.
            if let Some(dir) = &files_dir {
                for entry in &redo {
                    if let Ok(Some(meta)) = dir.metadata(entry.path()) {
                        if meta.kind != EntryKind::Dir {
                            remove_own(dir, entry.path(), false)?;
                        }
                    }
                }
            }
            let refill = format!("refill-{}", crate::create::new_hex(4)?);
            #[cfg(windows)]
            let mtime = Some(self.time_to_place()?.at);
            #[cfg(not(windows))]
            let mtime = None;
            self.write_staged(&container, &refill, &redo, mtime)?;
            let rdir = container.open_child_root(&refill)?;
            for entry in redo {
                let id = Self::staged_is(&rdir, entry.path(), &entry).ok_or_else(|| {
                    fail(
                        "ws/recycle-staging",
                        format!(
                            "{} could not be staged again whole; nothing more was placed",
                            entry.path()
                        ),
                    )
                })?;
                sources.push((entry, refill.clone(), id));
            }
            self.notes.push(
                "staged files that were missing or not whole were written again from the store \
                 before they were placed"
                    .to_string(),
            );
        }
        drop(files_dir);
        // Durable before its name is in the tree (not under `--no-sync`): a
        // name the tree holds then always has its bytes, whatever a power
        // loss undoes (review round 3, finding 1).
        if self.durable {
            let t = Instant::now();
            let staged: Vec<String> = sources
                .iter()
                .filter(|(entry, _, _)| matches!(entry, ManifestEntry::File { .. }))
                .map(|(entry, dir, _)| format!("{dir}/{}", entry.path()))
                .collect();
            self.counts.synced += Self::sync_files(&container, &staged)?;
            self.timings.push(("sync", ms(t)));
        }
        drop(container);
        sources.sort_by(|a, b| a.0.path().cmp(b.0.path()));
        let mut touched: BTreeSet<String> = BTreeSet::new();
        let mut first = true;
        for (entry, dir, checked) in &sources {
            let (inode, mtime, _) = checked;
            let rel = entry.path().to_string();
            let up = rel.rsplit_once('/').map(|(u, _)| u.to_string());
            if let Some(up) = &up {
                tree.ensure_dir_all(up).map_err(|err| {
                    self.stopped(refusal(
                        "ws/recycle-path-taken",
                        format!(
                            "{up} could not be made a directory in the tree ({}): something \
                             took its place after the tree was cleared",
                            err.message
                        ),
                        JsonObject::from([("path", JsonValue::from(up.as_str()))]),
                    ))
                })?;
                let mut at = up.as_str();
                touched.insert(at.to_string());
                while let Some((above, _)) = at.rsplit_once('/') {
                    touched.insert(above.to_string());
                    at = above;
                }
            }
            touched.insert(String::new());
            let from = format!("{sname}/{dir}/{rel}");
            // Still the very file that was checked (a rewrite in place since
            // moves its ctime, whatever it does to the mtime): else nothing
            // more is placed, and the next run checks it again.
            if inode.is_some() {
                let now = stat_at(&parent, &from)?.map(|(_, id)| id);
                if now != Some(*checked) {
                    return Err(fail(
                        "ws/recycle-staging",
                        format!(
                            "the staged {rel} changed after it was checked; nothing more was \
                             placed: `--continue` checks it again"
                        ),
                    ));
                }
            }
            if let Err(err) = parent.rename_noreplace(&from, &format!("{tname}/{rel}")) {
                return Err(self.stopped(refusal(
                    "ws/recycle-path-taken",
                    format!(
                        "{rel} could not be placed ({}): {}",
                        err.message,
                        if tree.metadata(&rel).ok().flatten().is_some() {
                            "something took that name after the tree was cleared; it is kept, \
                             and the commit's file waits in the staging directory"
                        } else {
                            "the commit's file waits in the staging directory"
                        }
                    ),
                    JsonObject::from([("path", JsonValue::from(rel.as_str()))]),
                )));
            }
            if first {
                first = false;
                crash_point("ws-recycle:mid-place");
            }
            if let (Some(ino), Ok(Some((meta, (now, written, Some(ctime)))))) =
                (inode, stat_at(&tree, &rel))
            {
                if now == Some(*ino) && written == *mtime {
                    self.placed
                        .insert(rel.clone(), (*ino, meta.len, *mtime, ctime));
                }
            }
            self.counts.written += 1;
        }
        self.finish_place(&parent, &tree, &sname, &same_tree, touched, t)
    }

    /// The staging folder is not as ckpt made it any more, so nothing in it is
    /// used or removed. What it held is in the store: without the folder, the
    /// next run writes it again.
    pub(super) fn staging_is_not_ours(&self, err: CheckpointError) -> CheckpointError {
        if err.code != staging::CHANGED && err.code != stage::NOT_STAGED {
            return err;
        }
        refusal(
            "ws/recycle-staging",
            format!(
                "{}. Move that folder away, or give it another name, then {} writes the commit's \
                 files again",
                err.message.trim_end_matches('.'),
                self.command("--continue")
            ),
            err.detail.clone(),
        )
    }

    /// The rest of [`Self::place`]: the gitlinks' directories, the syncs of
    /// every directory touched, the tree's identity again, and the emptied
    /// staging container (only `rmdir`).
    pub(super) fn finish_place(
        &mut self,
        parent: &PlatformRootedDir,
        tree: &PlatformRootedDir,
        sname: &str,
        same_tree: &dyn Fn(&PlatformRootedDir) -> bool,
        mut touched: BTreeSet<String>,
        t: Instant,
    ) -> Result<(), CheckpointError> {
        // Gitlinks: the empty directory git makes for each.
        for gitlink in &self.git_tree.gitlinks {
            tree.ensure_dir_all(gitlink)?;
            touched.insert(
                gitlink
                    .rsplit_once('/')
                    .map(|(u, _)| u.to_string())
                    .unwrap_or_default(),
            );
        }
        for dir in &touched {
            sync_directory(tree, dir)?;
        }
        if !same_tree(parent) {
            return Err(fail(
                "ws/recycle-tree-changed",
                format!(
                    "{} was replaced while files were placed into it; look at it before going on",
                    self.tree_path.display()
                ),
            ));
        }
        // The staging container is empty of files now: only `rmdir`.
        if parent.metadata(sname)?.is_some() {
            let container = staging::reopen(parent, &self.parent_path(), sname)?;
            let mut listed: Vec<(String, bool)> = Vec::new();
            list_files(&container, "", &mut listed)?;
            let mut dirs: Vec<&String> =
                listed.iter().filter(|(_, d)| *d).map(|(p, _)| p).collect();
            dirs.sort_by_key(|d| std::cmp::Reverse(d.matches('/').count()));
            for dir in dirs {
                let _ = remove_own(&container, dir, true);
            }
            drop(container);
            if staging::remove_emptied(parent, sname).is_err() {
                self.notes.push(self.staging_left_note());
            }
        }
        sync_directory(parent, "")?;
        self.timings.push(("place", ms(t)));
        Ok(())
    }

    // ---- verify, index, git ------------------------------------------

    /// Make the bytes of every file at `paths` (relative to `dir`) durable:
    /// writeback is started for all of them first, then each is opened,
    /// `fdatasync`ed and closed by one of a few threads, so no more than that
    /// many are open at once. Any file that cannot be opened or synced is an
    /// error (`ws/recycle-not-durable`), never skipped (review round 3,
    /// finding 2). Never a filesystem-wide sync, which waits for every dirty
    /// page of the disk, other processes' builds included. Measured on 544
    /// files (round 2): one at a time 1.7-2.2 s; 8 threads 0.9 s (1.05 s right
    /// after a build); writeback started first, then 8 threads, 0.25-0.54 s
    /// (0.26 s right after a build). Returns how many were synced.
    pub(super) fn sync_files(
        dir: &PlatformRootedDir,
        paths: &[String],
    ) -> Result<u64, CheckpointError> {
        const THREADS: usize = 8;
        let not_durable = |rel: &str, why: String| {
            fail(
                "ws/recycle-not-durable",
                format!(
                    "{rel} could not be made durable ({why}); nothing more was placed and git \
                     was not switched: `--continue` tries again"
                ),
            )
        };
        let open = |rel: &str| -> Result<std::fs::File, CheckpointError> {
            dir.open_regular_file(rel)
                .map_err(|e| not_durable(rel, e.message))?
                .ok_or_else(|| not_durable(rel, "it is not there".to_string()))
        };
        for rel in paths {
            checkpoint_fs::start_writeback(&open(rel)?);
        }
        let next = std::sync::atomic::AtomicUsize::new(0);
        let failed: std::sync::Mutex<Option<CheckpointError>> = std::sync::Mutex::new(None);
        let synced = std::sync::atomic::AtomicU64::new(0);
        std::thread::scope(|scope| {
            for _ in 0..THREADS.min(paths.len()) {
                scope.spawn(|| loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let Some(rel) = paths.get(i) else { break };
                    // Windows flushes only through a handle with write
                    // access (DESIGN B9); elsewhere the read handle does.
                    #[cfg(windows)]
                    let opened = dir
                        .open_regular_file_write(rel)
                        .map_err(|e| not_durable(rel, e.message))
                        .and_then(|f| {
                            f.ok_or_else(|| not_durable(rel, "it is not there".to_string()))
                        });
                    #[cfg(not(windows))]
                    let opened = open(rel);
                    let done = opened.and_then(|file| {
                        file.sync_data()
                            .map_err(|e| not_durable(rel, e.to_string()))
                    });
                    match done {
                        Ok(()) => {
                            synced.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                        Err(err) => {
                            let mut slot = failed.lock().unwrap_or_else(|p| p.into_inner());
                            slot.get_or_insert(err);
                            break;
                        }
                    }
                });
            }
        });
        if let Some(err) = failed.into_inner().unwrap_or_else(|p| p.into_inner()) {
            return Err(err);
        }
        Ok(synced.into_inner())
    }
}
