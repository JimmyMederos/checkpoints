//! The registry's operations: listing, reading and writing records, adopting
//! a tree, and its markers.

use super::*;

impl Registry {
    pub fn open(store: impl Into<PathBuf>) -> Registry {
        Registry {
            store: store.into(),
        }
    }

    pub fn store(&self) -> &Path {
        &self.store
    }

    pub(super) fn rel(id: &str) -> String {
        format!("{REGISTRY_DIR}/{id}.json")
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
            let outcome = match authority.read_file_bounded(&rel, RECORD_BUDGET) {
                Ok(Some(bytes)) => parse_json_bytes(&bytes)
                    .map_err(|e| e.message)
                    .and_then(|v| Record::from_json(&v))
                    .and_then(|r| {
                        if r.workspace_id == stem {
                            Ok(r)
                        } else {
                            Err(format!(
                                "file is named {stem} but the record says {}",
                                r.workspace_id
                            ))
                        }
                    }),
                // Vanished between listing and reading (a concurrent reclaim).
                Ok(None) => continue,
                Err(err) => Err(err.message),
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
        let listing = self.list()?;
        if let Some(record) = listing.records.iter().find(|r| r.workspace_id == selector) {
            return Ok(record.clone());
        }
        let by_name: Vec<&Record> = listing
            .records
            .iter()
            .filter(|r| r.name == selector)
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
        let path = match std::fs::canonicalize(selector) {
            Ok(canonical) => strip_verbatim(canonical),
            Err(_) => checkpoint_fs::lexical_resolve(Path::new(selector)),
        };
        if let Some(text) = path.to_str() {
            let mut matches: Vec<&Record> =
                listing.records.iter().filter(|r| r.path == text).collect();
            matches.sort_by_key(|r| is_history(&r.state));
            if let Some(record) = matches.first() {
                return Ok((*record).clone());
            }
        }
        Err(refusal(
            "ws/no-such-workspace",
            format!("no workspace is registered as `{selector}` (by id, name or path)"),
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
        mut f: impl FnMut(&mut Record, &Listing) -> Result<T, CheckpointError>,
    ) -> Result<(Record, T), CheckpointError> {
        self.locked(command, || {
            let listing = self.list()?;
            let mut record = listing
                .records
                .iter()
                .find(|r| r.workspace_id == workspace_id)
                .cloned()
                .ok_or_else(|| {
                    refusal(
                        "ws/no-such-workspace",
                        format!("workspace {workspace_id} is no longer registered"),
                        detail([("workspace_id", JsonValue::from(workspace_id))]),
                    )
                })?;
            // A `ws new` run writes its own `creating` record under its
            // workspace lock, not this one (`update_own_creating`), so no
            // other command may write it back: an unchanged record is left
            // alone, and a change is refused.
            let own_creating = record.state == STATE_CREATING && record.recycled_from.is_none();
            if own_creating && command != "ws-new" {
                let before = record.clone();
                let value = f(&mut record, &listing)?;
                if record != before {
                    return Err(refusal(
                        "ws/creating",
                        format!(
                            "{} is still being created (`ckpt ws new`); finish it with `ckpt ws \
                             new {} --continue` (or undo it with `--abandon`)",
                            before.name, before.name
                        ),
                        detail([("workspace_id", JsonValue::from(workspace_id))]),
                    ));
                }
                return Ok((record, value));
            }
            let value = f(&mut record, &listing)?;
            let authority = PlatformRootedDir::open(&self.store)?;
            self.write_record(&authority, &record)?;
            Ok((record, value))
        })
    }

    /// Read-modify-write the `creating` record of the `ws new` operation
    /// `op`, for the run that holds the workspace's own lock
    /// ([`Self::create_lock`]) from its intent to its end, WITHOUT the store
    /// lock. Only such a run writes a `creating` record of `ws new` (every
    /// other verb refuses one and writes nothing to it; `--continue` and
    /// `--abandon` take the same lock), so that lock is the record's
    /// cross-process exclusion; readers take no lock, and the write is one
    /// rename. `f` may refuse; nothing is written then. A record that is not
    /// `creating` with this `op` refuses `ws/busy`.
    ///
    /// Durability is the caller's choice per write (the write-ahead rule):
    /// a `barrier` syncs the staged file and the directory, so this version
    /// survives a power loss and may guard an effect outside the store that
    /// follows it; otherwise only the staged file is synced, so a power loss
    /// leaves this version or the previous one, each whole (never a torn or
    /// empty record), and the run falls back to that earlier phase.
    pub(crate) fn update_own_creating<T>(
        &self,
        workspace_id: &str,
        op: &str,
        barrier: bool,
        f: impl FnOnce(&mut Record) -> Result<T, CheckpointError>,
    ) -> Result<(Record, T), CheckpointError> {
        let authority = PlatformRootedDir::open(&self.store)?;
        let rel = Self::rel(workspace_id);
        let gone = || {
            refusal(
                "ws/no-such-workspace",
                format!("workspace {workspace_id} is no longer registered"),
                detail([("workspace_id", JsonValue::from(workspace_id))]),
            )
        };
        let bytes = authority
            .read_file_bounded(&rel, RECORD_BUDGET)?
            .ok_or_else(gone)?;
        let mut record = parse_json_bytes(&bytes)
            .map_err(|e| e.message)
            .and_then(|v| Record::from_json(&v))
            .map_err(|why| {
                refusal(
                    "ws/busy",
                    format!("the ws new record {rel} cannot be read ({why})"),
                    detail([("workspace_id", JsonValue::from(workspace_id))]),
                )
            })?;
        if record.workspace_id != workspace_id
            || record.state != STATE_CREATING
            || record.create.as_ref().map(|c| c.op.as_str()) != Some(op)
        {
            return Err(refusal(
                "ws/busy",
                "the ws new record changed under this run",
                detail([("workspace_id", JsonValue::from(workspace_id))]),
            ));
        }
        let value = f(&mut record)?;
        if barrier {
            self.write_record(&authority, &record)?;
        } else {
            let mut bytes = canonical_bytes(&record.to_json())?;
            bytes.push(b'\n');
            authority
                .stage_publication(REGISTRY_DIR, "write", &bytes, PublishOptions::DURABLE)?
                .promote(
                    REGISTRY_DIR,
                    &format!("{workspace_id}.json"),
                    PublishOptions::ATOMIC_ONLY,
                )?;
        }
        Ok((record, value))
    }

    /// `ws new`'s intent: write the `creating` record, under the store lock,
    /// unless its name is taken by a live workspace or its path is claimed by
    /// another record (`ws/name-taken`, `ws/new-path-claimed`).
    pub fn begin_create(&self, record: &Record) -> Result<(), CheckpointError> {
        self.locked("ws-new", || self.begin_create_locked(record))
    }

    /// [`Self::begin_create`] for a caller that already holds the store lock.
    pub fn begin_create_locked(&self, record: &Record) -> Result<(), CheckpointError> {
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
                    && (r.path == record.path
                        || r.restore
                            .as_ref()
                            .is_some_and(|op| op.in_progress() && op.target == record.path))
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
                r.state == STATE_RECLAIMING && Path::new(&record.path).starts_with(&r.path)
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
            let authority = PlatformRootedDir::open(&self.store)?;
            self.write_record(&authority, record)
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
        let dir = self.store.join(REGISTRY_DIR);
        let busy = |why: String| {
            refusal(
                "ws/stale-busy",
                format!("another stale reclaim or move-back is running on this store ({why}); nothing was done"),
                JsonObject::new(),
            )
        };
        std::fs::create_dir_all(&dir).map_err(|err| busy(err.to_string()))?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(dir.join(".stale-run.lock"))
            .map_err(|err| busy(err.to_string()))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(busy("its lock is held".to_string())),
            Err(std::fs::TryLockError::Error(err)) => Err(busy(err.to_string())),
        }
    }

    /// The bytes of a marker naming `workspace_id` with `nonce`, for a tree
    /// of this store (`ws restore` writes one into the tree it stages).
    pub(crate) fn marker_bytes(
        &self,
        workspace_id: &str,
        nonce: &str,
    ) -> Result<Vec<u8>, CheckpointError> {
        let store_real = std::fs::canonicalize(&self.store)
            .map(strip_verbatim)
            .unwrap_or_else(|_| self.store.clone());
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
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(dir.join(format!(".new-{workspace_id}.lock")))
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
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(dir.join(format!(".recycle-{workspace_id}.lock")))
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
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(dir.join(format!(".restore-{workspace_id}.lock")))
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
        let Ok(file) = std::fs::File::open(&path) else {
            return Ok(());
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
        let (record, ()) = self.update("ws run", workspace_id, |record| {
            if record.state != STATE_READY {
                return Err(refusal(
                    "ws/not-ready",
                    format!(
                        "workspace {} is {}, not ready{}",
                        record.name,
                        record.state,
                        if record.state == STATE_QUARANTINED || record.state == STATE_HELD {
                            format!("; `ckpt ws reclaim {} --move-back` returns it", record.name)
                        } else {
                            String::new()
                        }
                    ),
                    detail([("state", JsonValue::from(record.state.as_str()))]),
                ));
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
                keep: false,
            });
            record.released_at = None;
            record.last_seen_at = now_iso();
            Ok(())
        })?;
        Ok(record)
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

    /// Clear a session shown to have ended WITHOUT recording a release
    /// (`ws release --undo`: the person keeps the workspace).
    pub fn clear_ended_session(
        &self,
        workspace_id: &str,
        unit: &str,
    ) -> Result<(), CheckpointError> {
        self.update("ws release", workspace_id, |record| {
            if record.session.as_ref().is_some_and(|s| s.unit == unit) {
                record.session = None;
            }
            Ok(())
        })
        .map(|_| ())
    }

    /// The session in `unit` was seen to end: clear it and record the
    /// release (if none is recorded). Only when that is still the record's
    /// session; anything else is left alone. Returns whether it wrote.
    pub fn end_session(&self, workspace_id: &str, unit: &str) -> Result<bool, CheckpointError> {
        let (_, wrote) = self.update("ws run", workspace_id, |record| {
            if record.session.as_ref().is_none_or(|s| s.unit != unit) {
                return Ok(false);
            }
            let keep = record.session.as_ref().is_some_and(|s| s.keep);
            record.session = None;
            if record.released_at.is_none() && !keep {
                record.released_at = Some(now_iso());
            }
            Ok(true)
        })?;
        Ok(wrote)
    }

    /// Mark a ready workspace released (`released`) or in use again, under
    /// the store lock. Only a `ready` record can change: a reclaim in
    /// progress or done owns the record's lifecycle. Releasing twice keeps
    /// the first time.
    pub fn set_released(
        &self,
        workspace_id: &str,
        released: bool,
    ) -> Result<Record, CheckpointError> {
        let (record, ()) = self.update("ws release", workspace_id, |record| {
            if record.state != STATE_READY {
                return Err(refusal(
                    "ws/not-ready",
                    format!(
                        "workspace {} is {}, not ready: only a ready workspace can be released or taken back",
                        record.name, record.state
                    ),
                    detail([
                        ("workspace_id", JsonValue::from(record.workspace_id.as_str())),
                        ("state", JsonValue::from(record.state.as_str())),
                    ]),
                ));
            }
            let _ = crate::restore::git::clear_own_ready_lock(record);
            if !released {
                record.released_at = None;
            } else if record.released_at.is_none() {
                record.released_at = Some(now_iso());
            }
            // A running session's end follows the latest word: kept after
            // `--undo`, a release again after `ws release`.
            if let Some(session) = record.session.as_mut() {
                session.keep = !released;
            }
            Ok(())
        })?;
        Ok(record)
    }

    /// Register an existing working tree. See the module docs for what it
    /// writes; it never moves, renames or deletes anything.
    pub fn adopt(&self, request: AdoptRequest<'_>) -> Result<AdoptOutcome, CheckpointError> {
        if let Some(name) = request.name {
            validate_name(name)?;
        }
        let tree = canonical_tree(request.tree)?;
        let tree_text = tree
            .to_str()
            .ok_or_else(|| {
                refusal(
                    "ws/path-not-utf8",
                    "the registry stores paths as UTF-8 text; this path is not",
                    detail([("path", JsonValue::from(tree.to_string_lossy().as_ref()))]),
                )
            })?
            .to_owned();
        let meta = std::fs::metadata(&tree).map_err(|e| {
            refusal(
                "ws/path-unreadable",
                format!("cannot inspect {tree_text}: {e}"),
                detail([("path", JsonValue::from(tree_text.as_str()))]),
            )
        })?;
        if !meta.is_dir() {
            return Err(refusal(
                "ws/not-a-directory",
                format!("{tree_text} is not a directory"),
                detail([("path", JsonValue::from(tree_text.as_str()))]),
            ));
        }
        let store_real = std::fs::canonicalize(&self.store)
            .map(strip_verbatim)
            .unwrap_or_else(|_| self.store.clone());
        if tree.starts_with(&store_real) {
            return Err(refusal(
                "ws/inside-store",
                "a store's own directory cannot be registered as a workspace",
                detail([
                    ("path", JsonValue::from(tree_text.as_str())),
                    (
                        "store",
                        JsonValue::from(store_real.to_string_lossy().as_ref()),
                    ),
                ]),
            ));
        }

        let outcome = self.locked("ws-adopt", || {
            self.adopt_locked(&request, &tree, &tree_text, &store_real)
        })?;
        let git_excluded = exclude_marker_from_git(&tree);
        Ok(AdoptOutcome {
            git_excluded,
            ..outcome
        })
    }

    pub(super) fn adopt_locked(
        &self,
        request: &AdoptRequest<'_>,
        tree: &Path,
        tree_text: &str,
        store_real: &Path,
    ) -> Result<AdoptOutcome, CheckpointError> {
        let listing = self.list()?;
        let authority = PlatformRootedDir::open(&self.store)?;
        let tree_dir = PlatformRootedDir::open(tree)?;
        let marker = read_marker(&tree_dir)?;
        let outcome = |record: Record, kind: AdoptKind| AdoptOutcome {
            record,
            kind,
            git_excluded: None,
        };

        if let Some(retained) = listing.records.iter().find(|record| {
            record.state == STATE_PRESERVED
                && (record.path == tree_text
                    || matches!(&marker, MarkerRead::Valid(m)
                        if m.workspace_id == record.workspace_id
                            && m.marker_nonce == record.marker_nonce))
        }) {
            return Err(refusal(
                "ws/preserved",
                "this workspace is preserved with retained artifacts; recover into a fresh workspace instead of re-adopting its identity",
                detail([("workspace_id", JsonValue::from(retained.workspace_id.as_str()))]),
            ));
        }

        // A path whose workspace is being reclaimed, or one inside it, is
        // not ours to adopt: its tree is (or is about to be) in the trash
        // area. (A reclaim that judged the tree before this record existed
        // refuses as its intent is written, under this same lock.)
        if let Some(busy) = listing
            .records
            .iter()
            .find(|r| r.state == STATE_RECLAIMING && Path::new(tree_text).starts_with(&r.path))
        {
            let inside = if busy.path == tree_text {
                String::new()
            } else {
                format!(" (inside {})", busy.path)
            };
            return Err(refusal(
                "ws/reclaiming",
                format!(
                    "{tree_text}{inside} is being reclaimed ({}); finish it with `ckpt ws \
                     reclaim {} --yes`",
                    busy.workspace_id, busy.name
                ),
                detail([("workspace_id", JsonValue::from(busy.workspace_id.as_str()))]),
            ));
        }
        // A path a restore is bringing a workspace back to belongs to that
        // restore: the tree there (or about to be) is that workspace's, with
        // a marker the record takes only when the restore finishes.
        if let Some(busy) = listing.records.iter().find(|r| {
            r.state == STATE_RESTORING
                && r.restore
                    .as_ref()
                    .is_some_and(|op| op.target == tree_text || r.path == tree_text)
        }) {
            return Err(refusal(
                "ws/restoring",
                format!(
                    "{} is being restored there ({}); finish it with `ckpt ws restore {} --yes`",
                    busy.name, busy.workspace_id, busy.name
                ),
                detail([("workspace_id", JsonValue::from(busy.workspace_id.as_str()))]),
            ));
        }
        // A path `ws new` is creating a workspace at belongs to that run.
        if let Some(busy) = listing.records.iter().find(|r| {
            r.state == STATE_CREATING
                && (r.path == tree_text
                    || matches!(&marker, MarkerRead::Valid(m) if m.workspace_id == r.workspace_id))
        }) {
            return Err(refusal(
                "ws/creating",
                format!(
                    "{} is being created there by `ckpt ws new` ({}); finish it with `ckpt ws \
                     new {} --continue`",
                    busy.name, busy.workspace_id, busy.name
                ),
                detail([("workspace_id", JsonValue::from(busy.workspace_id.as_str()))]),
            ));
        }
        // A tree a recycle is turning into another workspace belongs to it.
        if let Some(busy) = listing
            .records
            .iter()
            .find(|r| r.path == tree_text && r.state == STATE_RECYCLING)
        {
            return Err(refusal(
                "ws/recycling",
                format!(
                    "{} is being recycled into workspace `{}` (`ckpt ws new --recycle`); finish it \
                     with `ckpt ws new {} --continue`",
                    tree_text,
                    busy.recycle.as_ref().map_or("?", |r| r.into_name.as_str()),
                    busy.recycle.as_ref().map_or("?", |r| r.into_name.as_str()),
                ),
                detail([("workspace_id", JsonValue::from(busy.workspace_id.as_str()))]),
            ));
        }
        // 1. Already registered at this path. (A reclaimed record is
        // history: a new tree at the same path is a new workspace.)
        if let Some(existing) = listing
            .records
            .iter()
            .find(|r| r.path == tree_text && r.state == STATE_READY)
        {
            let agrees = matches!(&marker, MarkerRead::Valid(m)
                if m.workspace_id == existing.workspace_id
                    && m.marker_nonce == existing.marker_nonce);
            if agrees {
                return Ok(outcome(existing.clone(), AdoptKind::AlreadyRegistered));
            }
            let bytes = Marker {
                workspace_id: existing.workspace_id.clone(),
                marker_nonce: existing.marker_nonce.clone(),
            }
            .to_bytes(store_real)?;
            tree_dir.durable_write(MARKER_FILE, &bytes, PublishOptions::DURABLE)?;
            let mut touched = existing.clone();
            touched.last_seen_at = now_iso();
            self.write_record(&authority, &touched)?;
            return Ok(outcome(touched, AdoptKind::MarkerRepaired));
        }

        // 2. The marker names a registered workspace that lives elsewhere.
        let mut kind = AdoptKind::Registered;
        if let MarkerRead::Valid(m) = &marker {
            if let Some(old) = listing.records.iter().find(|r| {
                r.workspace_id == m.workspace_id
                    && r.marker_nonce == m.marker_nonce
                    && r.state == STATE_READY
            }) {
                if liveness(old).is_ok() {
                    // The original still stands: this tree is a copy of it
                    // and gets a fresh identity.
                    kind = AdoptKind::Copied {
                        of: old.workspace_id.clone(),
                    };
                } else {
                    let from = old.path.clone();
                    let mut moved = old.clone();
                    moved.path = tree_text.to_owned();
                    moved.last_seen_at = now_iso();
                    self.write_record(&authority, &moved)?;
                    return Ok(outcome(moved, AdoptKind::Moved { from }));
                }
            }
        }

        // 3. New identity.
        self.register_new(
            request, &listing, &authority, &tree_dir, tree_text, store_real, kind,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn register_new(
        &self,
        request: &AdoptRequest<'_>,
        listing: &Listing,
        authority: &PlatformRootedDir,
        tree_dir: &PlatformRootedDir,
        tree_text: &str,
        store_real: &Path,
        kind: AdoptKind,
    ) -> Result<AdoptOutcome, CheckpointError> {
        // A reclaimed workspace gives its name back.
        let taken = |name: &str| {
            listing
                .records
                .iter()
                .any(|r| r.name == name && !is_history(&r.state))
        };
        let name = match request.name {
            Some(name) if taken(name) => {
                return Err(refusal(
                    "ws/name-taken",
                    format!("a workspace named `{name}` is already registered"),
                    detail([("name", JsonValue::from(name))]),
                ));
            }
            Some(name) => name.to_owned(),
            None => {
                let base = derived_name(Path::new(tree_text));
                let mut candidate = base.clone();
                let mut n = 2;
                while taken(&candidate) {
                    candidate = format!("{base}-{n}");
                    n += 1;
                }
                candidate
            }
        };
        let id_bytes = random_bytes_from(&GetrandomSource, 8)?;
        let nonce_bytes = random_bytes_from(&GetrandomSource, 16)?;
        let now = now_iso();
        // The effective policy: the tree's own file, else the project's.
        let policy_hash = crate::policy::effective_hash(Path::new(tree_text), store_real);
        let record = Record {
            workspace_id: format!("ws-{}", hex(&id_bytes)),
            name,
            path: tree_text.to_owned(),
            project_id: request.project_id.map(str::to_owned),
            base_checkpoint: None,
            base_vcs_rev: None,
            policy_hash,
            backend: BACKEND_ADOPTED.to_string(),
            state: STATE_READY.to_string(),
            created_at: now.clone(),
            last_seen_at: now,
            rescue_head: None,
            released_at: None,
            session: None,
            marker_nonce: hex(&nonce_bytes),
            reclaim: None,
            restore: None,
            create: None,
            recycle: None,
            recycled_from: None,
        };
        // Marker first: a crash between the two leaves an unclaimed marker,
        // which a later adopt treats as foreign and replaces. The other
        // order would leave a record whose tree can never agree with it.
        let marker_bytes = Marker {
            workspace_id: record.workspace_id.clone(),
            marker_nonce: record.marker_nonce.clone(),
        }
        .to_bytes(store_real)?;
        tree_dir.durable_write(MARKER_FILE, &marker_bytes, PublishOptions::DURABLE)?;
        self.write_record(authority, &record)?;
        Ok(AdoptOutcome {
            record,
            kind,
            git_excluded: None,
        })
    }
}
