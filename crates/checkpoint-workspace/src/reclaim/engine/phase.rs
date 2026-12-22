//! The phase checks on a reclaim's registry transitions (HAZARDS H170): a
//! run puts a record back to `ready`, or moves it on, only from the phase
//! it planned with, never over what another run made of the record.

use super::*;

/// Take the rescue stamp off the head of a workspace that is about to be
/// `ready` again, as `ws restore` does. A run can be killed, or stop, after it
/// stamped the head and before it deleted anything; with the stamp `gc` would
/// close the live workspace's saves 30 days later. BEFORE the record, under
/// the same store lock: killed between the two, the record is not `ready` yet,
/// and a reclaim that goes on stamps the head again.
pub(super) fn unstamp(store: &Path, workspace_id: &str) -> Result<(), CheckpointError> {
    let publisher = Publisher::open(store)?;
    let head = super::super::rescue::head_name(workspace_id);
    match HeadStore::new(&publisher).unstamp_workspace_rescue(head, workspace_id) {
        Err(err) if err.code != "head/missing" => Err(err),
        _ => Ok(()),
    }
}

impl Run<'_> {
    /// Put the record back to `ready` after a rename that did not happen, or
    /// one undone. Only while this run's own intent stands and nothing has
    /// been deleted ([`may_roll_back`]): a record another run moved on
    /// (`deleting`, `reclaimed`, quarantined, held, ready again) is left as
    /// it is and the answer is `ws/busy` (H170).
    ///
    /// It may wait when nothing else may any more: the tree is in its place.
    pub(super) fn rollback_intent(&self) -> Result<(), CheckpointError> {
        wait_limit::with_reserve(|| self.rollback_intent_now())
    }

    fn rollback_intent_now(&self) -> Result<(), CheckpointError> {
        let op = self.op.clone();
        let stale = self.stale.is_some();
        let (_, cleanup) = self
            .registry
            .update("ws-reclaim", &self.record.workspace_id, |r| {
                if !may_roll_back(r, &op) {
                    return Err(changed_under_run(
                        r,
                        PHASE_INTENT,
                        "it was not put back to ready",
                    ));
                }
                unstamp(&self.store, &r.workspace_id)?;
                let cleanup = r.reclaim.as_ref().and_then(|i| i.vcs_cleanup.clone());
                r.state = STATE_READY.to_string();
                r.reclaim = None;
                // A stale reclaim stopped because the tree is in use or
                // changed: it is not done with, whatever its release said.
                if stale {
                    r.released_at = None;
                }
                Ok(cleanup)
            })?;
        // The tree is back at its path: a quarantine lock of this operation
        // goes (only that one; H114).
        if let Some(cleanup) = cleanup {
            super::super::cleanup::quarantine_unlock(&cleanup, &self.record.workspace_id, &op);
        }
        Ok(())
    }

    /// The record as it stands now, read again (never the plan's copy, and
    /// never a fallback to it when the registry cannot be read). `None` only
    /// when the registry holds no record of the workspace; a record file that
    /// cannot be read, or a store that cannot be looked at, is an error.
    pub(super) fn reread(&self) -> Result<Option<Record>, CheckpointError> {
        if let Err(err) = std::fs::symlink_metadata(self.registry.store()) {
            if err.kind() != std::io::ErrorKind::NotFound {
                return Err(refusal(
                    "ws/cannot-tell",
                    format!("the registry cannot be read: {err}"),
                    JsonObject::new(),
                ));
            }
        }
        let listing = self.registry.list()?;
        let id = &self.record.workspace_id;
        if let Some(damaged) = listing
            .damaged
            .iter()
            .find(|d| Path::new(&d.file).file_stem().and_then(|s| s.to_str()) == Some(id))
        {
            return Err(refusal(
                "ws/reclaim-record-damaged",
                format!(
                    "the record of {} cannot be read: {}",
                    self.record.name, damaged.reason
                ),
                JsonObject::new(),
            ));
        }
        Ok(listing.records.into_iter().find(|r| &r.workspace_id == id))
    }

    /// The record as it stands now, which must still be this run's operation
    /// at `phase`; anything else stops the run with the tree left at
    /// `trash_path` and nothing deleted.
    pub(super) fn record_at(
        &self,
        phase: &str,
        trash_path: &Path,
    ) -> Result<Record, CheckpointError> {
        let why = format!(
            "the tree was left at {} and nothing was deleted",
            trash_path.display()
        );
        let now = self
            .reread()
            .map_err(|err| refusal(err.code, format!("{}; {why}", err.message), err.detail))?;
        match now {
            Some(now) if still_at(&now, &self.op, phase) => Ok(now),
            other => Err(match other {
                Some(now) => changed_under_run(&now, phase, &why),
                None => refusal(
                    "ws/busy",
                    format!(
                        "the record of {} is gone from the registry; {why}",
                        self.record.name
                    ),
                    JsonObject::new(),
                ),
            }),
        }
    }

    /// The rename into the trash failed: is the tree that was checked
    /// (`identity`) still at its path? `None` when it is, and the record may
    /// go back to `ready`. Otherwise the refusal to give: the tree was moved,
    /// removed or taken by another run, or the look itself failed (EACCES,
    /// EMFILE...). The record is then not put back to `ready`, since a ready
    /// record with no tree has no way out, and the message says what is known.
    pub(super) fn not_in_place(
        &self,
        trash: &Trash,
        identity: HandleIdentity,
        record: &Record,
        err: &CheckpointError,
    ) -> Option<CheckpointError> {
        let look = || trash.parent.open_child_root(&trash.name);
        let here = match wait_limit::with_reserve(look) {
            Ok(dir) if dir.identity() == identity => return None,
            Ok(_) => format!("is no longer at {}", record.path),
            Err(look) if look.code == "ENOENT" => format!("is no longer at {}", record.path),
            Err(look) => format!(
                "could not be confirmed at {} ({})",
                record.path, look.message
            ),
        };
        // What the registry says now, never the plan's copy of the record.
        let state = match self.reread() {
            Ok(Some(now)) => now.state,
            Ok(None) => "missing".to_string(),
            Err(_) => "unreadable".to_string(),
        };
        Some(refusal(
            "ws/trash-rename-failed",
            format!(
                "could not move {} into the trash area: {}. The tree that was checked {here}, \
                 so its record was not put back to ready (it says {state}). Look with `ckpt ws \
                 list`; {}",
                record.path,
                err.message,
                self.stale_retry().unwrap_or_else(|| format!(
                    "a reclaiming record is finished or reported by {}",
                    advice::named_command(&self.store, advice::selector(record), "--yes")
                ))
            ),
            JsonObject::from([("code", JsonValue::from(err.code))]),
        ))
    }

    /// The trash area that the record names, opened again. `None`: there is
    /// none in the folder the workspace was in, so no tree of this operation is
    /// in one either (another reclaim removes the trash area when it has
    /// emptied it). One that is there and cannot be opened, or is not as ckpt
    /// makes it, is an error. So is a folder on another disk than the tree was
    /// on: the mount point of a disk that is not mounted says nothing about
    /// what is on the disk.
    pub(super) fn reopen_trash(
        &self,
        record: &Record,
        info: &ReclaimInfo,
    ) -> Result<Option<Trash>, CheckpointError> {
        let path = PathBuf::from(&info.trash_path);
        let parent_path = Path::new(&record.path).parent().ok_or_else(|| {
            refusal(
                "ws/trash-mismatch",
                "the recorded path has no parent",
                JsonObject::new(),
            )
        })?;
        let expect = parent_path.join(TRASH_DIR).join(&info.op);
        if !checkpoint_fs::ntfs::same_path(&path, &expect) {
            return Err(refusal(
                "ws/trash-mismatch",
                format!(
                    "the recorded trash path {} is not {}",
                    path.display(),
                    expect.display()
                ),
                JsonObject::new(),
            ));
        }
        let name = Path::new(&record.path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        let parent = PlatformRootedDir::open(parent_path)?;
        let absent =
            |gone: bool| {
                if gone && on_another_disk(&parent, parent_path, info) {
                    return Err(refusal(
                        "ws/cannot-tell",
                        format!(
                        "{} is on another disk now than when {} was moved to {}: the disk with \
                         the tree is most likely not mounted there. Nothing was changed; mount \
                         it and run this again. If that disk is gone for good, its files are in \
                         the store, as the head {} (`ckpt restore-files` writes them into the \
                         folder that --root names, with --accept-different-root), and ckpt \
                         forgets the workspace once {} is moved out of its folder",
                        parent_path.display(),
                        record.name,
                        path.display(),
                        record.workspace_id,
                        self.registry.store().join(Registry::rel(&record.workspace_id)).display()
                    ),
                        JsonObject::new(),
                    ));
                }
                Ok(gone)
            };
        if absent(parent.metadata(TRASH_DIR)?.is_none())? {
            return Ok(None);
        }
        let root = tree_checks::open_trash(&parent, parent_path, false)?;
        absent(root.metadata(&info.op)?.is_none())?;
        Ok(Some(Trash {
            parent,
            name,
            root,
            op: info.op.clone(),
            path,
            tree: RefCell::default(),
        }))
    }
}

/// Is `parent` on another disk than the tree whose identity the record holds
/// (`device:inode`)? The trash area is always beside the tree, on its disk.
///
/// The device number alone does not say so: Linux numbers btrfs, ZFS, NFS,
/// device-mapper and USB disks as it finds them, so the same disk can have
/// another number after a restart. When `parent` is still the folder that the
/// record names (its inode, and when it was made where both tell that), only
/// the number changed. A record from before that was recorded is not judged.
/// Windows's number is the volume's own serial, which stays.
///
/// Not told apart: another disk mounted at `parent` itself, whose top folder
/// has the same inode on every disk of that kind, where the filesystem does not
/// say when the folder was made.
fn on_another_disk(parent: &PlatformRootedDir, at: &Path, info: &ReclaimInfo) -> bool {
    let was = info.dir_identity.as_deref().and_then(|text| {
        let (device, _) = text.split_once(':')?;
        device.parse::<u64>().ok()
    });
    let Some(recorded) = info.parent_identity.as_deref() else {
        return false;
    };
    let now = crate::restore::dir_identity(at).unwrap_or_else(|| identity_text(parent.identity()));
    was.is_some_and(|device| device != parent.identity().device)
        && (cfg!(windows) || !renumbered(recorded, &now))
}

/// The same directory, whatever the number of its device: `device:inode[:birth
/// ns]`, the birth compared where both have one.
fn renumbered(was: &str, now: &str) -> bool {
    let [was, now] = [was, now].map(|text| text.split(':').skip(1).collect::<Vec<_>>());
    let same = was.iter().zip(&now).all(|(was, now)| was == now);
    same && !was.is_empty() && !now.is_empty()
}

/// May a run of operation `op` put this record back to `ready`? Only while
/// its intent stands as it wrote it: `reclaiming`, phase `intent`, nothing
/// deleted. A second run that resumed the same operation and moved it on
/// must not be undone by the first (H170).
pub(crate) fn may_roll_back(record: &Record, op: &str) -> bool {
    record.state == STATE_RECLAIMING
        && record
            .reclaim
            .as_ref()
            .is_some_and(|i| i.op == op && i.phase == PHASE_INTENT && !i.delete_started)
}

/// May a fresh run of operation `op`, planned from `planned` (read under the
/// reclaim lock), write its intent over `current`, a `reclaiming` record?
/// Only when it resumes its own interrupted operation in place exactly as
/// planned. The record must be unchanged since the plan, every field of it
/// (the reclaim operation, `started_at`, the rescue, the digest, the policy
/// hash, `last_seen_at`...). It must also be `reclaiming`, operation `op`,
/// nothing deleted, at phase `intent` or `deleting`. `deleting` is the tree
/// a person moved back from the trash after a crash before the first unlink,
/// as `ws/policy-changed` advises. A record another run rewrote after the
/// plan is never overwritten, even one that came back to the same phase,
/// nor one whose delete has begun (H170).
pub(crate) fn resumes_own_intent(current: &Record, planned: &Record, op: &str) -> bool {
    current == planned
        && current.state == STATE_RECLAIMING
        && current.reclaim.as_ref().is_some_and(|i| {
            i.op == op
                && !i.delete_started
                && (i.phase == PHASE_INTENT || i.phase == PHASE_DELETING)
        })
}

/// Does the record still stand where a run of operation `op` planned from:
/// `reclaiming`, this operation, at `phase`? (H170)
pub(crate) fn still_at(record: &Record, op: &str, phase: &str) -> bool {
    record.state == STATE_RECLAIMING
        && record
            .reclaim
            .as_ref()
            .is_some_and(|i| i.op == op && i.phase == phase)
}

/// `ws/busy` for a record that is no longer where this run left it.
pub(super) fn changed_under_run(
    record: &Record,
    expected_phase: &str,
    what: &str,
) -> CheckpointError {
    let phase = record.reclaim.as_ref().map_or("none", |i| i.phase.as_str());
    refusal(
        "ws/busy",
        format!(
            "the reclaim record of {} changed under this run (it says {}, phase {phase}, not \
             reclaiming, phase {expected_phase}): another run acted on it; {what}. Look with \
             `ckpt ws list`",
            record.name, record.state
        ),
        JsonObject::from([(
            "workspace_id",
            JsonValue::from(record.workspace_id.as_str()),
        )]),
    )
}

#[cfg(test)]
mod tests;
