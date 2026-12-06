//! Inode-bound lock custody, guard coordination and publication/removal.

use super::owner::{owner_provably_dead, parse_stamp, OwnerStamp};
use super::{lock_held, pause_point, ClaimOutcome, StoreLock, GUARD_FILE, LOCK_FILE, STAMP_BUDGET};
use crate::rand::{default_source, try_staging_name};
use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::error::io as io_err;
use checkpoint_fs::{PlatformRootedDir, PublishOptions};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

/// The held OS lock on [`GUARD_FILE`]; released on drop (and by the kernel if
/// the process dies first).
pub(super) struct Guard(std::fs::File);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Take the guard through `authority` (the same rooted handle the lock file
/// is changed through, so a swapped store root cannot redirect it), waiting
/// at most `wait` (the caller caps it at the lock timeout it has left; one
/// attempt is always made).
pub(super) fn take_guard(
    authority: &PlatformRootedDir,
    wait: Duration,
) -> Result<Guard, CheckpointError> {
    // Create it once, ever; losing the creation race is fine.
    authority.create_file_exclusive_durable(GUARD_FILE, b"")?;
    let file = match authority.open_regular_file(GUARD_FILE) {
        Ok(Some(file)) => file,
        Ok(None) => {
            return Err(refusal(
                "lock/custody-uncertain",
                "the store's lock guard vanished while it was being opened",
                JsonObject::new(),
            ))
        }
        // A symlink, directory or special file where the guard belongs: safe
        // (nothing is followed or locked) but every writer is stuck until a
        // person clears it, so say exactly what and how.
        Err(error) if error.code == "fs/type-mismatch" => {
            return Err(refusal(
                "lock/guard-unusable",
                format!(
                    "{GUARD_FILE} in the store directory is not a regular file, so the store \
                     lock cannot be taken"
                ),
                JsonObject::from([
                    ("path", JsonValue::from(GUARD_FILE)),
                    (
                        "recover",
                        JsonValue::from(format!(
                            "remove {GUARD_FILE} from the store directory if no ckpt process is \
                             running; it is recreated empty on the next run"
                        )),
                    ),
                ]),
            ));
        }
        Err(error) => return Err(error),
    };
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Guard(file)),
            Err(std::fs::TryLockError::WouldBlock) => {
                if started.elapsed() >= wait {
                    return Err(lock_held(
                        "another process is changing the store lock and did not finish",
                        [
                            ("reclaimable", JsonValue::Bool(false)),
                            ("reason", JsonValue::from("guard-busy")),
                        ],
                    ));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(io_err(error, "lock the store guard", GUARD_FILE));
            }
        }
    }
}

impl StoreLock {
    /// Read the contended stamp and pin
    /// the inode the verdict was read from, so a later reclaim removes
    /// exactly that lock. The GC (authority-bound) path carries its own
    /// witness and gets `None` here.
    pub(super) fn observe_owner(
        &self,
    ) -> Result<(Option<OwnerStamp>, Option<checkpoint_fs::RemovalWitness>), CheckpointError> {
        if self.gc_custody {
            return Ok((self.read_owner()?, None));
        }
        let unreadable = || OwnerStamp {
            pid: None,
            host: None,
            started_at: None,
            pid_start: None,
            pid_ns: None,
            boot_id: None,
            unreadable: true,
        };
        let authority = self.open_root()?;
        match authority.witness_regular_file(LOCK_FILE) {
            Ok(None) => Ok((None, None)),
            Ok(Some(witness)) => match witness.read_bounded(STAMP_BUDGET.bytes) {
                // Verdict and witness come from the SAME open handle.
                Ok(bytes) => Ok((Some(parse_stamp(&bytes)), Some(witness))),
                Err(_) => Ok((Some(unreadable()), Some(witness))),
            },
            // Unwitnessable (symlink, directory, I/O): a lock we cannot pin
            // is a lock we cannot reclaim — it routes to the refusal paths.
            Err(_) => Ok((Some(unreadable()), None)),
        }
    }

    /// Stale-reclaim of exactly the judged lock. `Ok(true)` = we removed it;
    /// `Ok(false)` = it was already gone or the name now denotes a different
    /// inode (somebody else reclaimed first) — the caller just retries and
    /// will see the new owner. A missing witness on the plain path fails
    /// closed (`lock/held`): never fall back to unlink-by-name.
    pub(super) fn reclaim_judged(
        &mut self,
        judged: Option<checkpoint_fs::RemovalWitness>,
    ) -> Result<bool, CheckpointError> {
        if self.gc_custody {
            self.remove_lock_file()?;
            return Ok(true);
        }
        let Some(witness) = judged else {
            return Err(lock_held(
                format!(
                    "store lock at {} could not be pinned for a safe reclaim",
                    self.file.display()
                ),
                [
                    ("reclaimable", JsonValue::Bool(false)),
                    ("reason", JsonValue::from("lock-not-witnessable")),
                ],
            ));
        };
        pause_point("lock:stale-judged-before-reclaim");
        let authority = self.open_root()?;
        #[cfg(target_os = "macos")]
        if !self.bootstrap_admitted {
            crate::init::require_apfs_store(&authority)?;
        }
        authority.ensure_dir_all("tmp")?;
        let transition = format!(
            "tmp/{}",
            try_staging_name(default_source().as_ref(), "lock-reclaim")?
        );
        // Under the guard no other change to the name can fall between the
        // inode check and the rename: a contender that judged the same lock
        // earlier and lost the race finds a different inode here and loses.
        let _guard = take_guard(&authority, self.guard_wait())?;
        match authority.stage_witnessed_removal(LOCK_FILE, &transition, &witness) {
            Ok(Some(staged)) => {
                authority.finish_staged_removal(&staged)?;
                let _ = authority.remove_entry(&transition);
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(error) if error.code == "fs/file-identity-changed" => Ok(false),
            Err(error) => Err(error),
        }
    }

    // -- acquire internals ---------------------------------------------------

    /// One claim attempt: stage → link → dir-fsync → sweep
    pub(super) fn claim(&mut self, payload: &[u8]) -> Result<ClaimOutcome, CheckpointError> {
        if let Some(authority) = &self.authority {
            authority.revalidate_binding()?;
            #[cfg(target_os = "macos")]
            crate::init::require_apfs_store(authority)?;
            if self.gc_custody {
                let _guard = take_guard(authority, self.guard_wait())?;
                return if let Some(witness) =
                    authority.create_file_exclusive_durable(LOCK_FILE, payload)?
                {
                    Ok(ClaimOutcome::Acquired(Some(witness)))
                } else {
                    Ok(ClaimOutcome::Held)
                };
            }
            let staging = try_staging_name(default_source().as_ref(), "lock")?;
            let options = PublishOptions::DURABLE;
            let staged = authority.stage_named_publication("tmp", &staging, payload, options)?;
            let _guard = take_guard(authority, self.guard_wait())?;
            return match staged.promote_noreplace("", LOCK_FILE, options) {
                Ok(_) => match authority.witness_regular_file(LOCK_FILE)? {
                    Some(witness) if witness.read_bounded(STAMP_BUDGET.bytes)? == payload => {
                        Ok(ClaimOutcome::Acquired(Some(witness)))
                    }
                    _ => Ok(ClaimOutcome::Held),
                },
                Err(error) if error.code == "EEXIST" => Ok(ClaimOutcome::Held),
                Err(error) => Err(error),
            };
        }
        // Staging rides the platform-selected rooted authority: exclusive
        // wx create under tmp/ + file fsync through the pinned handles.
        #[cfg(target_os = "macos")]
        let authority = if self.bootstrap_admitted {
            PlatformRootedDir::open(&self.root)?
        } else {
            crate::init::open_or_create_writable_store_root(&self.root)?
        };
        #[cfg(not(target_os = "macos"))]
        let authority = PlatformRootedDir::open(&self.root)?;
        let identity = authority.identity();
        let staging = try_staging_name(default_source().as_ref(), "lock")?;
        let staged =
            authority.stage_named_publication("tmp", &staging, payload, PublishOptions::DURABLE)?;

        // THE ATOMIC CLAIM: link(staging → lock.json). EEXIST = held. The
        // fs lane exposes no hard-link primitive yet (see module doc), so
        // the effect runs through std on paths inside the witnessed root —
        // the source name was minted and fsynced THROUGH the authority.
        let staging_path = self.root.join("tmp").join(staged.staging_name());
        let _guard = match take_guard(&authority, self.guard_wait()) {
            Ok(guard) => guard,
            Err(error) => {
                // Our staged stamp must not outlive a claim that never ran.
                staged.discard();
                return Err(error);
            }
        };
        let claimed = std::fs::hard_link(&staging_path, &self.file);
        match claimed {
            Ok(()) => {
                // fsync the store-root dir while the new dirent exists
                // (before the staging sweep).
                sync_root_dir(&self.root)?;
                staged.discard(); // sweep staging THROUGH the pinned tmp handle
                let _ = identity;
                // CUSTODY WITNESS: pin the inode now at the name and prove it
                // carries OUR bytes. Release and stale-reclaim remove by
                // witness (identity re-checked at the rename), never by
                // whatever name happens to resolve later. If the name no
                // longer holds our stamp, a slower contender that had judged
                // the PREVIOUS lock stale already removed us in the window
                // between our link and this open: we do not hold the lock.
                match authority.witness_regular_file(LOCK_FILE)? {
                    Some(witness)
                        if witness.read_bounded(STAMP_BUDGET.bytes).ok().as_deref()
                            == Some(payload) =>
                    {
                        Ok(ClaimOutcome::Acquired(Some(witness)))
                    }
                    _ => Ok(ClaimOutcome::Held),
                }
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                staged.discard();
                Ok(ClaimOutcome::Held)
            }
            Err(e) => {
                staged.discard();
                Err(io_err(e, "claim lock", &self.file.display().to_string()))
            }
        }
    }

    /// `#readOwner`: absent = `None`; ANY read or
    /// parse failure = an UNREADABLE lock (fail-safe, never "no lock here").
    pub(super) fn read_owner(&self) -> Result<Option<OwnerStamp>, CheckpointError> {
        let authority = self.open_root()?;
        match authority.read_file_bounded(LOCK_FILE, STAMP_BUDGET) {
            Ok(None) => Ok(None),
            Ok(Some(bytes)) => Ok(Some(parse_stamp(&bytes))),
            // An unstattable/unreadable lock routes to the held/grace paths,
            // never to a reclaim-by-default.
            Err(_) => Ok(Some(OwnerStamp {
                pid: None,
                host: None,
                started_at: None,
                pid_start: None,
                pid_ns: None,
                boot_id: None,
                unreadable: true,
            })),
        }
    }

    /// `#ageMs`: mtime age of the lock file, or None
    /// when it cannot be stated — None refuses rather than reclaiming.
    pub(super) fn unreadable_age_ms(
        &self,
        judged: Option<&checkpoint_fs::RemovalWitness>,
    ) -> Option<u64> {
        // Age comes from the SAME pinned inode the reclaim will remove, not
        // from a by-name stat that could describe a replacement lock.
        let modified_ms = judged?.modified_ms();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs_f64()
            * 1000.0;
        (now_ms >= modified_ms).then_some((now_ms - modified_ms) as u64)
    }

    pub(super) fn remove_lock_file(&mut self) -> Result<(), CheckpointError> {
        if let Some(authority) = &self.authority {
            authority.revalidate_binding()?;
            let Some(witness) = self.lock_witness.take() else {
                let Some(witness) = authority.witness_regular_file(LOCK_FILE)? else {
                    return Ok(());
                };
                let owner = parse_stamp(&witness.read_bounded(STAMP_BUDGET.bytes)?);
                if owner.unreadable
                    || owner.host.as_deref() != Some(self.host.as_str())
                    || !owner_provably_dead(&owner)
                {
                    return Err(refusal(
                        "lock/held",
                        "the authority-bound GC lock is not safely reclaimable",
                        JsonObject::from([(
                            "file",
                            JsonValue::from(self.file.display().to_string()),
                        )]),
                    ));
                }
                self.lock_witness = Some(witness);
                return self.remove_lock_file();
            };
            authority.ensure_dir_all("tmp")?;
            let transition = format!(
                "tmp/{}",
                try_staging_name(default_source().as_ref(), "lock-release")?
            );
            let _guard = take_guard(authority, self.guard_wait())?;
            let staged = authority
                .stage_witnessed_removal(LOCK_FILE, &transition, &witness)?
                .ok_or_else(|| {
                    refusal(
                        "lock/held",
                        "the witnessed GC lock vanished before release",
                        JsonObject::new(),
                    )
                })?;
            authority.finish_staged_removal(&staged)?;
            // Retain the zero-byte transition as truthful release evidence.
            // Re-resolving this attacker-visible temporary name for cleanup
            // could delete a replacement entry rather than the witnessed
            // lock inode.
            return Ok(());
        }
        // The plain path removes through `release` / `reclaim_judged`, both
        // witness-bound. There is deliberately NO unlink-by-name fallback:
        // reaching here without an authority is a custody bug, so refuse.
        Err(refusal(
            "lock/custody-uncertain",
            "refusing to remove the lock by name: no witnessed custody of the file",
            JsonObject::from([("file", JsonValue::from(self.file.display().to_string()))]),
        ))
    }
}

/// Directory fsync after the claim: real on POSIX, honest no-op on Windows
/// (the same posture the fs backend pins for `sync_dir`).
fn sync_root_dir(root: &Path) -> Result<(), CheckpointError> {
    #[cfg(unix)]
    {
        std::fs::File::open(root)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| io_err(e, "sync store root dir", &root.display().to_string()))
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        Ok(())
    }
}
