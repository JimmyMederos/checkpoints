//! The registry's operations: listing, reading and writing records, adopting
//! a tree, and its markers.

use super::*;

use checkpoint_fs::ntfs::{path_within, same_path};

/// Whether two recorded paths name one place: on Windows, however their
/// letter case differs (HAZARDS W31).
pub(super) fn same_place(a: &str, b: &str) -> bool {
    same_path(Path::new(a), Path::new(b))
}

/// The record of the workspace `id`, or why it cannot be read.
fn read_record(store: &PlatformRootedDir, id: &str) -> Result<Option<Record>, String> {
    let bytes = store.read_file_bounded(&Registry::rel(id), RECORD_BUDGET);
    let Some(bytes) = bytes.map_err(|err| err.message)? else {
        return Ok(None);
    };
    let value = parse_json_bytes(&bytes).map_err(|err| err.message)?;
    let record = Record::from_json(&value)?;
    if record.workspace_id != id {
        let says = &record.workspace_id;
        return Err(format!("file is named {id} but the record says {says}"));
    }
    Ok(Some(record))
}

impl Registry {
    pub fn open(store: impl Into<PathBuf>) -> Registry {
        Registry {
            store: store.into(),
            restore_record: None,
            leaves_trees_alone: false,
        }
    }

    /// The same, for what changes records and writes nothing into a tree, not the
    /// marker either: Git can be deleting the tree just now.
    pub fn leaving_trees_alone(self) -> Registry {
        Registry {
            leaves_trees_alone: true,
            ..self
        }
    }

    pub fn store(&self) -> &Path {
        &self.store
    }

    pub(crate) fn rel(id: &str) -> String {
        format!("{REGISTRY_DIR}/{id}.json")
    }

    /// The record of the workspace `id`. `None`: there is none that can be read.
    pub(crate) fn read(&self, id: &str) -> Option<Record> {
        self.try_read(id).ok()?
    }

    /// `Err`: there is one that cannot be read, and why.
    pub(super) fn try_read(&self, id: &str) -> Result<Option<Record>, String> {
        let store = PlatformRootedDir::open(&self.store).map_err(|err| err.message)?;
        read_record(&store, id)
    }

    /// Every record, without taking the lock. A store with no registry is an
    /// empty listing; a file that cannot be read is listed as damaged.
    pub fn list(&self) -> Result<Listing, CheckpointError> {
        let mut listing = Listing::default();
        if std::fs::symlink_metadata(&self.store).is_err() {
            return Ok(listing);
        }
        let authority = PlatformRootedDir::open(&self.store)?;
        // A directory read in several `getdents` calls is not a snapshot: a
        // record replaced by rename while it is read (every update is one,
        // and `ws new` renames its own record without the store lock) can
        // come back twice, or not at all (tmpfs moves the replacing name).
        // Holding the store lock does not prevent that. A read in one call is
        // a snapshot (Linux, where the directory fits the buffer). Otherwise:
        // record files are only created and removed under the store lock, so
        // read the names again until two reads agree and take every name any
        // read saw, once. A name gone since reads as absent below.
        let mut names: BTreeSet<String> = BTreeSet::new();
        let mut previous: Option<BTreeSet<String>> = None;
        for _ in 0..LIST_READS {
            let Some((entries, whole)) = authority.read_dir_whole(REGISTRY_DIR)? else {
                break;
            };
            let read: BTreeSet<String> = entries
                .iter()
                .filter_map(|e| e.name.to_str())
                .filter(|name| is_record_file(name).is_some())
                .map(str::to_owned)
                .collect();
            names.extend(read.iter().cloned());
            if whole || previous.as_ref() == Some(&read) {
                break;
            }
            previous = Some(read);
        }
        for name in names {
            let Some(stem) = is_record_file(&name) else {
                continue;
            };
            let rel = format!("{REGISTRY_DIR}/{name}");
            let outcome = match read_record(&authority, stem) {
                // Vanished between listing and reading (a concurrent reclaim).
                Ok(None) => continue,
                Ok(Some(record)) => Ok(record),
                Err(reason) => Err(reason),
            };
            match outcome {
                Ok(record) => listing.records.push(record),
                Err(reason) => listing.damaged.push(Damaged { file: rel, reason }),
            }
        }
        listing.records.sort_by(|a, b| {
            (&a.created_at, &a.workspace_id).cmp(&(&b.created_at, &b.workspace_id))
        });
        Ok(listing)
    }

    pub(crate) fn write_record(
        &self,
        authority: &PlatformRootedDir,
        record: &Record,
    ) -> Result<(), CheckpointError> {
        // Check the authority used for publication as well as the one used
        // to acquire the store lock.
        #[cfg(target_os = "macos")]
        checkpoint_store::init::require_apfs_store(authority)?;
        let mut bytes = canonical_bytes(&record.to_json())?;
        bytes.push(b'\n');
        authority.durable_write(
            &Self::rel(&record.workspace_id),
            &bytes,
            PublishOptions::DURABLE,
        )?;
        Ok(())
    }

    /// Run `f` under the store lock, waiting for other holders as long as
    /// the caller's lock-wait policy allows (`--lock-timeout`; a library
    /// caller that set none gets the default).
    pub(crate) fn locked<T>(
        &self,
        command: &str,
        f: impl FnOnce() -> Result<T, CheckpointError>,
    ) -> Result<T, CheckpointError> {
        let wait = checkpoint_store::lock_wait().unwrap_or(checkpoint_store::DEFAULT_LOCK_WAIT);
        with_lock_waiting(&self.store, command, Some(wait), |_| f())
    }

    /// Find one workspace by id, by name, or by the path of its tree. A live
    /// record wins over a reclaimed one of the same name. Refuses
    /// `ws/no-such-workspace` or, when a name is ambiguous among reclaimed
    /// records, `ws/ambiguous` (use the id).
    pub fn resolve(&self, selector: &str) -> Result<Record, CheckpointError> {
        self.resolve_selector(selector, true)
    }

    /// Resolve an exact name or id without consulting the filesystem for a path alias.
    pub fn resolve_name_or_id(&self, selector: &str) -> Result<Record, CheckpointError> {
        self.resolve_selector(selector, false)
    }

    fn resolve_selector(
        &self,
        selector: &str,
        allow_path: bool,
    ) -> Result<Record, CheckpointError> {
        let listing = self.list()?;
        if let Some(record) = listing.records.iter().find(|r| r.workspace_id == selector) {
            return Ok(record.clone());
        }
        let by_name: Vec<&Record> = listing
            .records
            .iter()
            .filter(|r| r.name == selector && !reads_as_a_path(selector))
            .collect();
        let live: Vec<&Record> = by_name
            .iter()
            .copied()
            .filter(|r| !is_history(&r.state))
            .collect();
        match (live.len(), by_name.len()) {
            (1, _) => return Ok(live[0].clone()),
            (0, 1) => return Ok(by_name[0].clone()),
            (0, 0) => {}
            _ => {
                return Err(refusal(
                    "ws/ambiguous",
                    format!("more than one workspace is named `{selector}`; use its id"),
                    detail([(
                        "ids",
                        JsonValue::Array(
                            by_name
                                .iter()
                                .map(|r| JsonValue::from(r.workspace_id.as_str()))
                                .collect(),
                        ),
                    )]),
                ));
            }
        }
        if allow_path {
            let path = checkpoint_fs::ntfs::real_path(Path::new(selector))
                .unwrap_or_else(|_| checkpoint_fs::lexical_resolve(Path::new(selector)));
            if path.to_str().is_some() {
                let mut matches: Vec<&Record> = listing
                    .records
                    .iter()
                    .filter(|r| checkpoint_fs::ntfs::same_path(Path::new(&r.path), &path))
                    .collect();
                // One that waits in the trash area is not at its path, where
                // another one can be.
                matches.sort_by_key(|r| (is_history(&r.state), r.state != STATE_READY));
                if let Some(record) = matches.first() {
                    return Ok((*record).clone());
                }
            }
        }
        let kinds = if allow_path {
            "id, name or path"
        } else {
            "id or name"
        };
        Err(refusal(
            "ws/no-such-workspace",
            format!("no workspace is registered as `{selector}` (by {kinds})"),
            detail([
                ("selector", JsonValue::from(selector)),
                (
                    "damaged_registry_files",
                    count(listing.damaged.len() as u64),
                ),
            ]),
        ))
    }

    /// Read-modify-write one record under the store lock. `f` sees the
    /// record as it is NOW (not as the caller last read it) and may refuse;
    /// nothing is written then. Refuses `ws/no-such-workspace` when the
    /// record is gone.
    pub fn update<T>(
        &self,
        command: &str,
        workspace_id: &str,
        mut f: impl FnMut(&mut Record) -> Result<T, CheckpointError>,
    ) -> Result<(Record, T), CheckpointError> {
        self.update_seeing(command, workspace_id, |record, _| f(record))
    }

    /// [`Self::update`] whose `f` also sees the whole registry as listed
    /// under the store lock, to refuse on what other records say now.
    pub(crate) fn update_seeing<T>(
        &self,
        command: &str,
        workspace_id: &str,
        f: impl FnMut(&mut Record, &Listing) -> Result<T, CheckpointError>,
    ) -> Result<(Record, T), CheckpointError> {
        self.update_through(None, command, workspace_id, f)
    }

    /// `ws new`'s intent: write the `creating` record, under the store lock,
    /// unless its name is taken by a live workspace or its path is claimed by
    /// another record (`ws/name-taken`, `ws/new-path-claimed`).
    pub fn begin_create(&self, record: &Record) -> Result<(), CheckpointError> {
        self.locked("ws-new", || self.begin_create_locked(record))
    }

    /// [`Self::begin_create`] for a caller that already holds the store lock.
    pub fn begin_create_locked(&self, record: &Record) -> Result<(), CheckpointError> {
        let authority = PlatformRootedDir::open(&self.store)?;
        self.begin_create_locked_at(record, &authority)
    }

    pub(crate) fn begin_create_locked_at(
        &self,
        record: &Record,
        authority: &PlatformRootedDir,
    ) -> Result<(), CheckpointError> {
        {
            let listing = self.list()?;
            if let Some(other) = listing.records.iter().find(|r| {
                r.workspace_id != record.workspace_id
                    && r.name == record.name
                    && !is_history(&r.state)
            }) {
                return Err(refusal(
                    "ws/name-taken",
                    format!(
                        "a workspace named `{}` is already registered ({}, {})",
                        record.name, other.workspace_id, other.state
                    ),
                    detail([("name", JsonValue::from(record.name.as_str()))]),
                ));
            }
            if let Some(other) = listing.records.iter().find(|r| {
                r.workspace_id != record.workspace_id
                    && !is_history(&r.state)
                    && (same_place(&r.path, &record.path)
                        || r.restore.as_ref().is_some_and(|op| {
                            op.in_progress() && same_place(&op.target, &record.path)
                        }))
            }) {
                return Err(refusal(
                    "ws/new-path-claimed",
                    format!(
                        "{} is already the path of workspace `{}` ({})",
                        record.path, other.name, other.state
                    ),
                    detail([("workspace_id", JsonValue::from(other.workspace_id.as_str()))]),
                ));
            }
            // A tree being reclaimed is moved away and deleted: a workspace
            // built inside it would go with it. (A reclaim that judged the
            // tree before this record existed refuses as its intent is
            // written, under this same lock.)
            if let Some(other) = listing.records.iter().find(|r| {
                r.state == STATE_RECLAIMING
                    && path_within(Path::new(&record.path), Path::new(&r.path))
            }) {
                return Err(refusal(
                    "ws/new-path-claimed",
                    format!(
                        "{} is inside workspace `{}`, which is being reclaimed",
                        record.path, other.name
                    ),
                    detail([("workspace_id", JsonValue::from(other.workspace_id.as_str()))]),
                ));
            }
            self.write_record(authority, record)
        }
    }

    /// Remove the record of a `ws new` that never placed a tree (it never
    /// was a workspace). Only a `creating` record of operation `op`.
    pub fn discard_create(&self, workspace_id: &str, op: &str) -> Result<(), CheckpointError> {
        self.locked("ws-new", || {
            let listing = self.list()?;
            let Some(record) = listing
                .records
                .iter()
                .find(|r| r.workspace_id == workspace_id)
            else {
                return Ok(());
            };
            if record.state != STATE_CREATING
                || record.create.as_ref().map(|c| c.op.as_str()) != Some(op)
            {
                return Err(refusal(
                    "ws/busy",
                    "the workspace record changed under this run; nothing was removed",
                    detail([("workspace_id", JsonValue::from(workspace_id))]),
                ));
            }
            let authority = PlatformRootedDir::open(&self.store)?;
            authority.remove_entry(&Self::rel(workspace_id))?;
            let _ = authority.sync_directory(REGISTRY_DIR);
            Ok(())
        })
    }

    /// The lock a stale reclaim run (`ws reclaim --stale --yes`) and a
    /// `--move-back` hold for their whole duration, so two of them never act
    /// on the same store at once (a timer overlapping a person's run). Not
    /// the store lock: the reclaim takes that one in short turns while it
    /// works. `ws/stale-busy` when another run holds it.
    pub fn stale_run_lock(&self) -> Result<std::fs::File, CheckpointError> {
        self.take_lock(".stale-run.lock", |why| {
            refusal(
                "ws/stale-busy",
                format!("another stale reclaim or move-back is running on this store ({why}); nothing was done"),
                JsonObject::new(),
            )
        })
    }

    /// The bytes of a marker naming `workspace_id` with `nonce`, for a tree
    /// of this store (`ws restore` writes one into the tree it stages).
    pub(crate) fn marker_bytes(
        &self,
        workspace_id: &str,
        nonce: &str,
    ) -> Result<Vec<u8>, CheckpointError> {
        let store_real =
            checkpoint_fs::ntfs::real_path(&self.store).unwrap_or_else(|_| self.store.clone());
        Marker {
            workspace_id: workspace_id.to_string(),
            marker_nonce: nonce.to_string(),
        }
        .to_bytes(&store_real)
    }

    /// The lock one `ws new` of a workspace holds from its intent (or, for
    /// `--continue` / `--abandon`, from before it looks again) until it ends,
    /// so a second run of the same name never removes or rebuilds what the
    /// first is making. `ws/new-busy` when another run holds it. The file
    /// (`workspaces/.new-<id>.lock`, empty) is left in place when the run
    /// ends, as `ws restore`'s is: removing a lock file another process may
    /// have open would let two runs hold "the" lock at once.
    pub fn create_lock(&self, workspace_id: &str) -> Result<std::fs::File, CheckpointError> {
        let dir = self.store.join(REGISTRY_DIR);
        let busy = |why: String| {
            refusal(
                "ws/new-busy",
                format!(
                    "another `ws new` of {workspace_id} is running ({why}); nothing was done. \
                     Wait for it, then look with `ckpt ws list`"
                ),
                detail([("workspace_id", JsonValue::from(workspace_id))]),
            )
        };
        if is_record_file(&format!("{workspace_id}.json")) != Some(workspace_id) {
            return Err(busy("not a workspace id".to_string()));
        }
        std::fs::create_dir_all(&dir).map_err(|err| busy(err.to_string()))?;
        let file = super::reclaim_lock::open_lock(&dir.join(format!(".new-{workspace_id}.lock")))
            .map_err(|err| busy(err.to_string()))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(busy("its lock is held".to_string())),
            Err(std::fs::TryLockError::Error(err)) => Err(busy(err.to_string())),
        }
    }

    /// The lock one recycle of `workspace_id`'s tree holds for its whole run
    /// (`workspaces/.recycle-<id>.lock`), so two runs never act on one tree.
    /// `ws/recycle-busy` when another run holds it. Left in place when the
    /// run ends (see [`Self::create_lock`]).
    pub fn recycle_lock(&self, workspace_id: &str) -> Result<std::fs::File, CheckpointError> {
        let dir = self.store.join(REGISTRY_DIR);
        let busy = |why: String| {
            refusal(
                "ws/recycle-busy",
                format!(
                    "another recycle of {workspace_id}'s tree is running ({why}); nothing was \
                     done. Wait for it, then look with `ckpt ws list`"
                ),
                detail([("workspace_id", JsonValue::from(workspace_id))]),
            )
        };
        if is_record_file(&format!("{workspace_id}.json")) != Some(workspace_id) {
            return Err(busy("not a workspace id".to_string()));
        }
        std::fs::create_dir_all(&dir).map_err(|err| busy(err.to_string()))?;
        let file =
            super::reclaim_lock::open_lock(&dir.join(format!(".recycle-{workspace_id}.lock")))
                .map_err(|err| busy(err.to_string()))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(busy("its lock is held".to_string())),
            Err(std::fs::TryLockError::Error(err)) => Err(busy(err.to_string())),
        }
    }

    /// The lock one `ws restore` of `workspace_id` holds for its whole run
    /// (`workspaces/.restore-<id>.lock`, an advisory file lock the kernel
    /// releases when the process dies): a second restore of the same
    /// workspace refuses `ws/restore-busy` instead of racing it, and a
    /// `restoring` record whose lock is free is one a crashed run left.
    pub fn restore_lock(&self, workspace_id: &str) -> Result<std::fs::File, CheckpointError> {
        let dir = self.store.join(REGISTRY_DIR);
        let busy = |why: String| {
            refusal(
                "ws/restore-busy",
                format!(
                    "another `ws restore` of {workspace_id} is running ({why}); nothing was done. \
                     Wait for it, then look with `ckpt ws list`"
                ),
                detail([("workspace_id", JsonValue::from(workspace_id))]),
            )
        };
        if is_record_file(&format!("{workspace_id}.json")) != Some(workspace_id) {
            return Err(busy("not a workspace id".to_string()));
        }
        std::fs::create_dir_all(&dir).map_err(|err| busy(err.to_string()))?;
        let file =
            super::reclaim_lock::open_lock(&dir.join(format!(".restore-{workspace_id}.lock")))
                .map_err(|err| busy(err.to_string()))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(busy("its lock is held".to_string())),
            Err(std::fs::TryLockError::Error(err)) => Err(busy(err.to_string())),
        }
    }

    /// Refuse `ws/restore-busy` when a restore of `workspace_id` holds its
    /// lock now. Creates nothing: a look (`--dry-run`) leaves the store as it
    /// was.
    pub fn restore_running(&self, workspace_id: &str) -> Result<(), CheckpointError> {
        let path = self
            .store
            .join(REGISTRY_DIR)
            .join(format!(".restore-{workspace_id}.lock"));
        let file = match checkpoint_fs::wait_limit::bounded(|| std::fs::File::open(&path)) {
            Ok(file) => file,
            // A program can keep it from being opened: that is no answer.
            Err(err) if cfg!(windows) && err.kind() != std::io::ErrorKind::NotFound => {
                return Err(refusal(
                    "ws/cannot-tell",
                    format!(
                        "whether a `ws restore` of {workspace_id} is running cannot be told: \
                         {} cannot be opened ({err})",
                        path.display()
                    ),
                    detail([("workspace_id", JsonValue::from(workspace_id))]),
                ))
            }
            Err(_) => return Ok(()),
        };
        match file.try_lock_shared() {
            Ok(()) => Ok(()),
            Err(_) => Err(refusal(
                "ws/restore-busy",
                format!(
                    "a `ws restore` of {workspace_id} is running; look again when it has \
                     finished (`ckpt ws list`)"
                ),
                detail([("workspace_id", JsonValue::from(workspace_id))]),
            )),
        }
    }

    /// Run `f` under the store lock (the registry's own short critical
    /// section, for a caller that must read and write several things in one
    /// turn).
    pub(crate) fn with_store_lock<T>(
        &self,
        command: &str,
        f: impl FnOnce() -> Result<T, CheckpointError>,
    ) -> Result<T, CheckpointError> {
        self.locked(command, f)
    }

    /// Remove the record of `workspace_id` (the caller holds the store lock
    /// and has judged it: a recycle's `creating` record that never became a
    /// workspace).
    pub(crate) fn remove_locked(&self, workspace_id: &str) -> Result<(), CheckpointError> {
        let authority = PlatformRootedDir::open(&self.store)?;
        if authority.metadata(&Self::rel(workspace_id))?.is_some() {
            authority.remove_entry(&Self::rel(workspace_id))?;
            authority.sync_directory(REGISTRY_DIR)?;
        }
        Ok(())
    }

    /// Write `record` as it is (the caller holds the store lock).
    pub(crate) fn write_locked(&self, record: &Record) -> Result<(), CheckpointError> {
        let authority = PlatformRootedDir::open(&self.store)?;
        self.write_record(&authority, record)
    }

    /// Record that a `ws run` session in `unit` is about to start: the
    /// workspace is in use (no longer released). Only a ready workspace with
    /// no session on record; the caller has shown any earlier session ended
    /// and passes `ended` to clear it.
    pub fn begin_session(
        &self,
        workspace_id: &str,
        unit: &str,
        runner: Option<String>,
        ended: Option<&str>,
    ) -> Result<Record, CheckpointError> {
        self.begin_session_in(workspace_id, unit, runner, None, ended)
    }

    /// [`Self::begin_session`], with the boot the runner runs in (Windows:
    /// [`Session::boot`]).
    pub fn begin_session_in(
        &self,
        workspace_id: &str,
        unit: &str,
        runner: Option<String>,
        boot: Option<String>,
        ended: Option<&str>,
    ) -> Result<Record, CheckpointError> {
        let (record, ()) = self.update("ws run", workspace_id, |record| {
            if let Some(refused) = self.not_ready_to_run(record) {
                return Err(refused);
            }
            // A lock its own run left on it (stopped between its ready
            // record and its unlock) goes before the workspace is used.
            let _ = crate::restore::git::clear_own_ready_lock(record);
            match (&record.session, ended) {
                (None, _) => {}
                (Some(current), Some(gone)) if current.unit == gone => {}
                (Some(current), _) => {
                    return Err(refusal(
                        "ws/session-active",
                        format!(
                            "workspace {} already has a session ({}); one at a time",
                            record.name, current.unit
                        ),
                        detail([("unit", JsonValue::from(current.unit.as_str()))]),
                    ));
                }
            }
            record.session = Some(Session {
                unit: unit.to_string(),
                started_at: now_iso(),
                runner: runner.clone(),
                boot: boot.clone(),
                keep: false,
            });
            record.released_at = None;
            record.last_seen_at = now_iso();
            Ok(())
        })?;
        Ok(record)
    }

    /// `ws run`'s refusal of a workspace that is not ready (`None` when it
    /// is), naming the way back for one in the trash area.
    pub fn not_ready_to_run(&self, record: &Record) -> Option<CheckpointError> {
        if record.state == STATE_READY {
            return None;
        }
        Some(refusal(
            "ws/not-ready",
            format!(
                "workspace {} is {}, not ready{}",
                record.name,
                record.state,
                if record.state == STATE_QUARANTINED || record.state == STATE_HELD {
                    use crate::reclaim::{move_back_command, selector};
                    let back = move_back_command(&self.store, selector(record));
                    format!("; {back} returns it")
                } else {
                    crate::reclaim::advice::and_if_removed(&self.store, record)
                }
            ),
            detail([("state", JsonValue::from(record.state.as_str()))]),
        ))
    }

    /// The session in `unit` never started (its scope never ran the
    /// command): clear it and put back the release it replaced. Nothing is
    /// recorded as having happened. A word given during the session is the
    /// latest and stands: after `ws release --undo` the workspace is kept,
    /// after `ws release` it is released.
    pub fn abandon_session(
        &self,
        workspace_id: &str,
        unit: &str,
        released_before: Option<String>,
    ) -> Result<(), CheckpointError> {
        self.update("ws run", workspace_id, |record| {
            if let Some(session) = record.session.take_if(|s| s.unit == unit) {
                if !session.keep && record.released_at.is_none() {
                    record.released_at = released_before.clone();
                }
            }
            Ok(())
        })
        .map(|_| ())
    }

    /// The session in `unit` was seen to end: clear it and record the
    /// release (if none is recorded), unless `ws release --undo` kept the
    /// workspace while it ran. Only when that is still the record's session;
    /// anything else is left alone. A release is noted in the change journal
    /// (Windows), as [`Self::set_released`] does, so a stale reclaim can show
    /// the tree idle from the end of the session on.
    pub fn end_session(
        &self,
        workspace_id: &str,
        unit: &str,
    ) -> Result<SessionEnd, CheckpointError> {
        let (record, ended) = self.update("ws run", workspace_id, |record| {
            if record.session.as_ref().is_none_or(|s| s.unit != unit) {
                return Ok(SessionEnd::NotRecorded);
            }
            let keep = record.session.as_ref().is_some_and(|s| s.keep);
            record.session = None;
            if keep {
                return Ok(SessionEnd::Kept);
            }
            if record.released_at.is_none() {
                record.released_at = Some(now_iso());
            }
            Ok(SessionEnd::Released)
        })?;
        if ended == SessionEnd::Released {
            crate::activity::journal::note(self, Path::new(&record.path));
        }
        Ok(ended)
    }
}
