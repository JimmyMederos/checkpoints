//! The lock one reclaim of a workspace holds for its whole run (HAZARDS
//! H170).

use super::*;

impl Registry {
    /// The lock one reclaim of `workspace_id` holds from before its plan until
    /// it returns (`workspaces/.reclaim-<id>.lock`): `ws reclaim <ws> --yes`,
    /// each workspace a `ws reclaim --stale --yes` acts on (purge included),
    /// and `--move-back`. A `ckpt protect` holds it while it looks at the
    /// worktree and saves it, and a `ws new --recycle` from before its rescue
    /// until it returns, so neither moves the other's head. A second run refuses `ws/busy` before it looks,
    /// instead of resuming the first run's operation under it (HAZARDS
    /// H170). Left in place when the run ends (see [`Self::create_lock`]).
    ///
    /// `ws restore` does not take it, nor a reclaim the restore lock: the two
    /// act on disjoint record states (a reclaim from `ready`, `reclaiming`,
    /// `quarantined` or `held`; a restore from `reclaimed` or `restoring`),
    /// each transition a compare-and-swap under the store lock, and a reclaim
    /// of a `reclaimed` workspace only reports it.
    pub fn reclaim_lock(&self, workspace_id: &str) -> Result<std::fs::File, CheckpointError> {
        let busy = |why: String| reclaim_busy(workspace_id, &why);
        if is_record_file(&format!("{workspace_id}.json")) != Some(workspace_id) {
            return Err(busy("not a workspace id".to_string()));
        }
        self.take_lock(&format!(".reclaim-{workspace_id}.lock"), busy)
    }

    /// For a look beside others: `ws/busy` while a reclaim has `workspace_id`.
    /// `None`: there is no lock file, and a look makes none.
    pub(crate) fn look_lock(&self, id: &str) -> Result<Option<std::fs::File>, CheckpointError> {
        let path = self.store.join(REGISTRY_DIR);
        let path = path.join(format!(".reclaim-{id}.lock"));
        let file = match checkpoint_fs::wait_limit::bounded(|| std::fs::File::open(&path)) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            opened => opened.map_err(|err| reclaim_busy(id, &err.to_string()))?,
        };
        let taken = file.try_lock_shared();
        taken.map_err(|err| reclaim_busy(id, &err.to_string()))?;
        Ok(Some(file))
    }

    /// The lock that one `ckpt protect` holds from its first look to the end of
    /// its run. The system lets go of it when the process dies. `protect/busy`:
    /// another run has it.
    pub fn protect_lock(&self) -> Result<std::fs::File, CheckpointError> {
        self.take_lock(".protect.lock", |why| {
            refusal(
                "protect/busy",
                format!(
                    "another `ckpt protect` is at work on this project ({why}). Nothing was done \
                     here; that run saves what it finds"
                ),
                JsonObject::new(),
            )
        })
    }

    /// Take the lock file `name` beside the records, or say `busy`, at once.
    pub(super) fn take_lock(
        &self,
        name: &str,
        busy: impl Fn(String) -> CheckpointError,
    ) -> Result<std::fs::File, CheckpointError> {
        let dir = self.store.join(REGISTRY_DIR);
        std::fs::create_dir_all(&dir).map_err(|err| busy(err.to_string()))?;
        let file = open_lock(&dir.join(name)).map_err(|err| busy(err.to_string()))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(busy("its lock is held".to_string())),
            Err(std::fs::TryLockError::Error(err)) => Err(busy(err.to_string())),
        }
    }
}

/// Open the lock file at `path`, made when it is not there.
pub(super) fn open_lock(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    checkpoint_fs::wait_limit::bounded(|| {
        std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path)
    })
}

/// `ws/busy` for a reclaim of `workspace_id` that another run holds.
fn reclaim_busy(workspace_id: &str, why: &str) -> CheckpointError {
    refusal(
        "ws/busy",
        format!(
            "another reclaim or recycle of {workspace_id} is running, or a `ckpt protect` that \
             looks at it ({why}); nothing was done. Wait for it, then look with `ckpt ws list`"
        ),
        detail([("workspace_id", JsonValue::from(workspace_id))]),
    )
}
