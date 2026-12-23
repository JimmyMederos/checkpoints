//! `ws forget`: a copy of a project lets go of its record of a workspace that is
//! the first project's (HAZARDS H199).
//!
//! The record file in this store is all that is removed. The tree, its marker, its
//! registration and branch, the trash, the containers and the other store are the
//! first project's, and so is an operation that is not finished: it goes on from
//! that one's own record.
//!
//! What this store has saved of the workspace stays. `ckpt gc` goes by the heads,
//! and by the record only of a removed worktree ([`super::expiry`]), so it collects
//! no more without one ([`Registry::kept_here`]).
//!
//! The lock files of the workspace (`.new-<id>.lock` and the others) stay too, as
//! after `ws new --abandon`: to remove one that another process has open would let
//! two runs hold "the" lock. They are empty, and an id is not given twice. A session
//! is part of the record and goes with it; its scope is a run of the first project
//! and is not stopped. What was noted of the volumes' change journals is of no one
//! workspace.

use super::*;

use checkpoint_history::StoreReader;

use crate::reclaim::advice;

/// Files of this store that a run on one workspace holds.
const RUN_LOCKS: [&str; 4] = ["new", "reclaim", "recycle", "restore"];

/// A head of this store with what was saved of a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptHead {
    pub head: String,
    pub checkpoint: String,
    /// From when on `ckpt gc` closes it, with the record or without. `None`: never.
    pub gc_closes_at: Option<String>,
}

/// The saved files of a workspace are in several checkpoints of its head: some
/// changed while it was being deleted, and were saved once more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitRescue {
    /// Oldest first. Empty: an older ckpt noted that there are some, not which.
    pub checkpoints: Vec<String>,
}

impl SplitRescue {
    /// What to say beside a command that gets the files of `head`, which is the last
    /// of them alone.
    pub fn said(&self, store: &Path, head: &str) -> String {
        let short = |id: &String| id.get(..12).unwrap_or(id).to_owned();
        let which: Vec<String> = self.checkpoints.iter().map(short).collect();
        let which = if which.is_empty() {
            String::new()
        } else {
            format!(" ({}, oldest first)", which.join(", "))
        };
        format!(
            "That is only the last part: the saved files are in several checkpoints of that \
             head{which}, because some changed while the workspace was being deleted. {} lists \
             them; get the files of each into a folder of its own",
            advice::log_command(store, head)
        )
    }
}

/// Is the rescue of `record` in more than one checkpoint?
pub fn split_rescue(record: &Record) -> Option<SplitRescue> {
    let parts = |checkpoints: &[String]| {
        (checkpoints.len() > 1).then(|| SplitRescue {
            checkpoints: checkpoints.to_vec(),
        })
    };
    if let Some(info) = &record.reclaim {
        let noted = |note: &String| note.contains(crate::reclaim::SPLIT_RESCUE_NOTE);
        let unlisted = || {
            (info.rescue_checkpoints.is_empty() && info.note.as_ref().is_some_and(noted)).then(
                || SplitRescue {
                    checkpoints: Vec::new(),
                },
            )
        };
        if let Some(split) = parts(&info.rescue_checkpoints).or_else(unlisted) {
            return Some(split);
        }
    }
    parts(&record.recycle.as_ref()?.rescue_checkpoints)
}

impl Registry {
    /// The store of the project that has the workspace `record`, for `ws forget`.
    /// Refuses this project's own (`ws/own-workspace`), and one that cannot be told
    /// (`ws/cannot-tell`). Writes nothing.
    pub fn forgettable(&self, record: &Record) -> Result<PathBuf, CheckpointError> {
        self.forgettable_by(record, self.owner(record))
    }

    /// [`Self::forgettable`] where the owner was asked already ([`Self::owners`]).
    pub fn forgettable_by(
        &self,
        record: &Record,
        owner: Owner,
    ) -> Result<PathBuf, CheckpointError> {
        let (name, id) = (&record.name, &record.workspace_id);
        let shown = |store: Option<&Path>| {
            detail([
                ("workspace_id", JsonValue::from(id.as_str())),
                ("path", JsonValue::from(record.path.as_str())),
                (
                    "store",
                    store.map_or(JsonValue::Null, |store| {
                        JsonValue::from(store.to_string_lossy().as_ref())
                    }),
                ),
            ])
        };
        match owner {
            Owner::Another(store) => Ok(store),
            Owner::Ours => Err(refusal(
                "ws/own-workspace",
                format!(
                    "{name} ({id}) is this project's own workspace, and without its record \
                     nothing would know it. Nothing was changed. {}",
                    ends_it(&self.store, record)
                ),
                shown(Some(&self.store)),
            )),
            Owner::Unknown { store, why } => {
                let named = if is_history(&record.state) {
                    id
                } else {
                    &record.path
                };
                // There is no `ws adopt` on macOS yet.
                let way = if cfg!(target_os = "macos") {
                    String::new()
                } else {
                    let adopt = advice::adopt_command(&self.store, named);
                    format!(". Or, if the workspace is this project's, {adopt} says so")
                };
                Err(refusal(
                    "ws/cannot-tell",
                    format!(
                        "whether {name} ({id}) is another project's workspace cannot be told: \
                         {why}. Only a record of one that is known to be another's is dropped. \
                         Nothing was changed. If the other store cannot be read now, make it \
                         readable (attach its disk, say) and run this again{way}"
                    ),
                    shown(store.as_deref()),
                ))
            }
        }
    }

    /// Drop the record of the workspace `id` from this store, when it is another
    /// project's ([`Self::forgettable`], asked here under the store lock). Returns
    /// the record as it was and the store that has the workspace.
    pub fn forget(&self, id: &str) -> Result<(Record, PathBuf), CheckpointError> {
        checkpoint_format::seam::pause_point("ws-owner:before-gate");
        self.locked("ws-forget", || {
            let mut records = self.list()?.records.into_iter();
            let record = records.find(|r| r.workspace_id == id).ok_or_else(|| {
                refusal(
                    "ws/no-such-workspace",
                    format!("workspace {id} is no longer registered"),
                    detail([("workspace_id", JsonValue::from(id))]),
                )
            })?;
            let store = self.forgettable(&record)?;
            let _runs = self.no_run_on(id)?;
            crash_point("ws-forget:judged-record-standing");
            self.remove_record(id)?;
            crash_point("ws-forget:record-removed");
            Ok((record, store))
        })
    }

    /// Remove the record file of the workspace `id`. The caller holds the store lock.
    pub(super) fn remove_record(&self, id: &str) -> Result<(), CheckpointError> {
        let authority = PlatformRootedDir::open(&self.store)?;
        #[cfg(target_os = "macos")]
        checkpoint_store::init::require_apfs_store(&authority)?;
        authority.remove_entry(&Self::rel(id))?;
        // Without it a power loss can bring the record back, and nothing else.
        let _ = authority.sync_directory(REGISTRY_DIR);
        Ok(())
    }

    /// Refuse `ws/busy` while a command of this store works on the workspace `id`:
    /// one that began when the workspace was this project's still writes its record.
    /// The locks that are there are held until what is returned is dropped, and none
    /// is made.
    pub(super) fn no_run_on(&self, id: &str) -> Result<Vec<std::fs::File>, CheckpointError> {
        let dir = self.store.join(REGISTRY_DIR);
        let mut held = Vec::new();
        for verb in RUN_LOCKS {
            let path = dir.join(format!(".{verb}-{id}.lock"));
            let busy = |why: String| {
                refusal(
                    "ws/busy",
                    format!(
                        "a command of this store is at work on {id} ({}: {why}). Nothing was \
                         changed. Wait for it and run this again",
                        path.display()
                    ),
                    detail([("workspace_id", JsonValue::from(id))]),
                )
            };
            let opened = checkpoint_fs::wait_limit::bounded(|| {
                std::fs::OpenOptions::new().write(true).open(&path)
            });
            let file = match opened {
                Ok(file) => file,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(busy(err.to_string())),
            };
            match file.try_lock() {
                Ok(()) => held.push(file),
                Err(std::fs::TryLockError::WouldBlock) => return Err(busy("it is held".into())),
                Err(std::fs::TryLockError::Error(err)) => return Err(busy(err.to_string())),
            }
        }
        Ok(held)
    }

    /// The heads of this store with what was saved of `record`, where `gc` keeps a
    /// workspace's rescue for `days`. `Err`: they cannot be read, and why.
    pub fn kept_here(&self, record: &Record, days: u64) -> Result<Vec<KeptHead>, String> {
        let names: BTreeSet<&str> = record
            .rescue_head
            .as_deref()
            .into_iter()
            .chain([crate::reclaim::head_name(&record.workspace_id)])
            .collect();
        let heads = StoreReader::new(&self.store).heads;
        let mut kept = Vec::new();
        for name in names {
            let unread = |err: &dyn std::fmt::Display| format!("head {name}: {err}");
            if !heads.exists(name).map_err(|e| unread(&e.code_string()))? {
                continue;
            }
            let head = heads.read(name).map_err(|e| unread(&e.code_string()))?;
            let text = |key: &str| head.as_object()?.get(key)?.as_str();
            let checkpoint = text("checkpoint_id").ok_or_else(|| unread(&"no checkpoint"))?;
            kept.push(KeptHead {
                head: name.to_owned(),
                checkpoint: checkpoint.to_owned(),
                gc_closes_at: closes_at(&head, days),
            });
        }
        Ok(kept)
    }
}

/// When `ckpt gc` closes `head` for its age: as `gc/rescue.rs` of
/// `checkpoint-store` decides it.
fn closes_at(head: &JsonValue, days: u64) -> Option<String> {
    let head = head.as_object()?;
    let text = |key: &str| head.get(key).and_then(JsonValue::as_str);
    let is_rescue = head.get("rescue") == Some(&JsonValue::Bool(true))
        && text("workspace").is_some_and(|id| !id.is_empty())
        && !head
            .get("promoted")
            .is_some_and(checkpoint_format::js_truthy);
    let since = ["reclaimed_at", "updated_at", "created_at"];
    let since = since.into_iter().find_map(text).filter(|_| is_rescue)?;
    let ms = checkpoint_format::parse_iso_ms_utc(since)? as i64;
    let days = i64::try_from(days).ok()?.checked_mul(86_400_000)?;
    Some(iso_ms_utc(ms.checked_add(days)?))
}

/// What ends this project's own workspace `record`, instead of forgetting it.
fn ends_it(store: &Path, record: &Record) -> String {
    if cfg!(target_os = "macos") {
        return "No command on macOS ends a workspace yet".to_string();
    }
    let name = advice::selector(record);
    match record.state.as_str() {
        STATE_READY => format!(
            "{} shows what ending it would save and delete",
            advice::named_command(store, name, "--dry-run")
        ),
        STATE_CREATING => format!(
            "Its `ws new` is not finished: {}",
            advice::unfinished_new(store, record)
        ),
        STATE_RECYCLING => {
            let into = record.recycle.as_ref().map_or("?", |r| &r.into_name);
            format!(
                "It is being recycled into {into}: {} finishes that, {} lets go of it",
                advice::new_command(store, into, "--continue"),
                advice::new_command(store, into, "--abandon")
            )
        }
        STATE_RECLAIMING => format!(
            "Its reclaim is not finished: {}",
            adopt::goes_on(store, record)
        ),
        STATE_QUARANTINED | STATE_HELD => format!(
            "Its tree is in the trash area: {} returns it",
            advice::move_back_command(store, name)
        ),
        STATE_RESTORING => format!(
            "Its restore is not finished: {}",
            advice::unfinished_restore(store, record)
        ),
        STATE_RECLAIMED | STATE_RECYCLED => format!(
            "It is ended already, and the record is the way back to its files: {} shows how",
            advice::restore_command(store, record, &["--dry-run"])
        ),
        STATE_REMOVED => {
            let gone = advice::if_removed(store, record).unwrap_or_default();
            format!("It is ended already, and the record is the way back to its files. {gone}")
        }
        _ => "The record is all that says what became of it".to_string(),
    }
}
