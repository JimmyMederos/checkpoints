//! The fast path: stage the tree from the store and write the index from
//! the staged files' stats, all in private (H146, H147).

use super::*;

/// Content bytes per writer beyond the default number: every byte written
/// is hashed as a git blob first (H146), so a large tree is bound by
/// hashing, which more writers spread over more cores.
const BYTES_PER_EXTRA_WRITER: u64 = 64 << 20;
/// The most writers a large tree gets unasked.
const MAX_SIZED_WRITERS: usize = 32;

/// The writers for `manifest`: `--threads` when given; otherwise the
/// default, plus one per [`BYTES_PER_EXTRA_WRITER`] of content, at most
/// the machine's cores and [`MAX_SIZED_WRITERS`].
fn writer_threads(request: &NewRequest, manifest: &TreeManifest) -> usize {
    if request.threads_explicit {
        return request.threads;
    }
    // The sizes may come from a damaged cache: never overflow on them.
    let bytes = manifest.entries().iter().fold(0u64, |total, e| match e {
        ManifestEntry::File { size, .. } => total.saturating_add(size.unwrap_or(0)),
        ManifestEntry::Link { .. } => total,
    });
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    sized_writers(request.threads, bytes, cores)
}

/// `default` writers plus one per [`BYTES_PER_EXTRA_WRITER`] of `bytes`, at
/// most `cores` and [`MAX_SIZED_WRITERS`], never fewer than `default`.
fn sized_writers(default: usize, bytes: u64, cores: usize) -> usize {
    let extra = usize::try_from(bytes / BYTES_PER_EXTRA_WRITER).unwrap_or(usize::MAX);
    let sized = default
        .saturating_add(extra)
        .min(cores)
        .min(MAX_SIZED_WRITERS);
    default.max(sized)
}

/// How often the journal is made to commit while a tree is written
/// ([`FreshOptions::commit_every`]).
const COMMIT_EVERY_MS: u64 = 100;

/// One index row to stat: path, git mode, blob id, the size written.
pub(super) type StatRow = (Vec<u8>, u32, [u8; 20], Option<u64>);

/// Stat of every entry of `rows` under `root`, in parallel, each checked
/// against what was written. A regular file's stat is the one `written`
/// carries (the `fstat` of the descriptor it was written through, after its
/// last change) when there is one; anything else (a link, a gitlink's
/// directory) is `lstat`ed by path.
#[cfg(unix)]
pub(super) fn stat_rows(
    root: &Path,
    rows: &[StatRow],
    written: &std::collections::HashMap<&str, &std::fs::Metadata>,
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
                        let carried = match *mode {
                            MODE_LINK | MODE_GITLINK => None,
                            _ => std::str::from_utf8(path)
                                .ok()
                                .and_then(|p| written.get(p).copied()),
                        };
                        let looked;
                        let meta = match carried {
                            Some(meta) => meta,
                            None => {
                                let full = root.join(std::ffi::OsStr::from_bytes(path));
                                looked = std::fs::symlink_metadata(&full).map_err(|e| {
                                    fail(
                                        "ws/new-index",
                                        format!(
                                            "{} could not be read back for the index: {e}",
                                            String::from_utf8_lossy(path)
                                        ),
                                    )
                                })?;
                                &looked
                            }
                        };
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
                            stat: index::EntryStat::of(meta),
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
    _written: &std::collections::HashMap<&str, &std::fs::Metadata>,
    _threads: usize,
) -> Result<Vec<index::IndexEntry>, CheckpointError> {
    Err(fail("ws/new-index", "the index is built on Unix only"))
}

/// What the fast path staged: files, links, bytes, synced; the index
/// built from the stat of every file it wrote; whether it imported.
pub(super) struct FastBuilt {
    pub files: u64,
    pub links: u64,
    pub bytes: u64,
    pub synced: bool,
    pub index: Vec<u8>,
    pub imported: bool,
}

/// Step 2 of the fast path (design section 3): the checkpoint (a fresh run
/// found it in the cache or imported it; a resumed run looks again), the
/// record written while the tree is staged (both durable before anything
/// is published), the tree written into S/tree, and the index from the
/// stat of every file, all private (the marker is written after, by
/// `prepare_tree`, on both paths).
pub(super) fn build_fast(
    run: &mut Run<'_>,
    resumed: bool,
    source: Option<Source>,
) -> Result<FastBuilt, CheckpointError> {
    let durable = run.plan.request.durability == Durability::Durable;
    let mut imported = false;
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
    let armed = checkpoint_format::seam::crash_points_armed();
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
        let written = stage(run, &tree, &manifest, durable, &mut before_place);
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
    if let Some(ms) = intent_ms {
        run.timings.push(("intent", ms));
    }
    let (report, index_bytes, laps) = match written {
        Ok(done) => done,
        Err(err) => {
            // A stored tree that is not git's is forgotten: the next run
            // imports it again.
            if err.code == "ws/new-content-mismatch" {
                import::forget(&run.plan.request.store, &tree);
            }
            // Nothing published: the container goes, and so does the record
            // (it never was a workspace).
            let _ = run.remove_staging();
            let op = run.create().op.clone();
            let _ = run.registry.discard_create(&run.record.workspace_id, &op);
            return Err(err);
        }
    };
    run.timings.push(("write", t.elapsed().as_millis() as u64));
    run.timings.extend(laps);
    Ok(FastBuilt {
        files: report.0,
        links: report.1,
        bytes: report.2,
        synced: report.3,
        index: index_bytes,
        imported,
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

pub(super) fn stage(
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
        admit_parent(&parent_path)?;
    }
    let mut laps = Laps::new();
    let parent = PlatformRootedDir::open(&parent_path)?;
    let sname = run
        .staging_name()
        .ok_or_else(|| fail("ws/new-staging", "the record names no staging directory"))?;
    let container = parent.create_private_child_root(&sname).map_err(|err| {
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
    let mut fresh = container.create_fresh_workspace_tree("tree")?;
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
        threads: writer_threads(&run.plan.request, &checkout),
        mtime: Some(pinned),
        // The record, the registration and the marker are synced right
        // after the tree is written: with the journal committed as the tree
        // goes, the first of those syncs does not wait for the metadata of
        // every new file at once (a whole second on a busy disk with a
        // large tree). A synced tree's barrier covers everything anyway.
        commit_every: (!durable && cfg!(target_os = "linux"))
            .then(|| Duration::from_millis(COMMIT_EVERY_MS)),
        ..FreshOptions::default()
    };
    let sync_each = durable && !checkpoint_fs::FILESYSTEM_SYNC_AVAILABLE;
    laps.lap("write.plan");
    // Every blob is checked against the git object id the index will name
    // for its path as it is written: the index is true by construction,
    // whatever the cache or the checkpoint says (HAZARDS H146).
    let checked = GitChecked::new(&reader.blobs, tree, &checkout)?;
    // Each regular file's stat comes back from the descriptor it was written
    // through, after its last change (mode, pinned mtime): the index is
    // built from it with no second look by path.
    let (written, stats) =
        write_fresh_tree_stat(&mut fresh, &rplan, &checked, &options, sync_each)?;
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
    // The marker is not written here: `prepare_tree` writes it, durably,
    // on both paths, after it is excluded from git (H159).
    // The index, from the stat of each entry in the private container: a
    // file's from its own descriptor, taken as it was written; a link's and
    // a gitlink directory's by `lstat`.
    let stats: std::collections::HashMap<&str, &std::fs::Metadata> = stats
        .iter()
        .map(|(path, meta)| (path.as_str(), meta))
        .collect();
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
    let entries = stat_rows(
        &tree_path,
        &rows,
        &stats,
        run.plan.request.threads.clamp(1, 8),
    )?;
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
    // The record naming this container is durable before anything else
    // is made from it.
    before_place()?;
    drop(container);
    Ok((
        (written.files, written.links, written.bytes, synced),
        index_bytes,
        laps.laps,
    ))
}

/// The store's blobs, each hashed as a git blob and compared with the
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
        _limit: u64,
    ) -> Result<Vec<u8>, CheckpointError> {
        let want = self
            .expect
            .get(hash.as_str())
            .ok_or_else(|| content_mismatch(format!("{} is not expected", hash.as_str())))?;
        self.inner.read_bytes_with_verifier(hash, |bytes| {
            let got = checkpoint_gitread::hash_object("blob", bytes)
                .map_err(|e| content_mismatch(e.to_string()))?;
            if &got != want {
                return Err(content_mismatch(format!(
                    "content {} is git blob {}, the tree names {}",
                    &hash.as_str()[..12],
                    got.to_hex(),
                    want.to_hex()
                )));
            }
            Ok(())
        })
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

#[cfg(test)]
mod writer_tests {
    use super::*;

    #[test]
    fn writers_grow_with_the_tree_within_the_cores_and_the_cap() {
        const MIB: u64 = 1 << 20;
        // A small tree keeps the default.
        assert_eq!(sized_writers(8, 13 * MIB, 48), 8);
        assert_eq!(sized_writers(8, 63 * MIB, 48), 8);
        // One more per 64 MiB.
        assert_eq!(sized_writers(8, 64 * MIB, 48), 9);
        assert_eq!(sized_writers(8, 640 * MIB, 48), 18);
        // At most the cap, and the cores.
        assert_eq!(sized_writers(8, 1536 * MIB, 48), MAX_SIZED_WRITERS);
        assert_eq!(sized_writers(8, 1536 * MIB, 12), 12);
        // Never fewer than the default, even on fewer cores.
        assert_eq!(sized_writers(8, 1536 * MIB, 4), 8);
        // Sizes no store holds do not overflow.
        assert_eq!(sized_writers(8, u64::MAX, 48), MAX_SIZED_WRITERS);
        assert_eq!(sized_writers(usize::MAX, u64::MAX, 48), usize::MAX);
    }
}
