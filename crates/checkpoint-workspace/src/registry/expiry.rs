//! What `ckpt gc` lets go of: the saves of worktrees that Git has no more, some
//! time after that was noted (`retention.removed_worktree_days`).
//!
//! Told by the registry record alone. A stamp on the head would do for this ckpt,
//! but 0.1.1 takes a stamped one for the rescue of a reclaim and closes it after 30
//! days. First the heads go (`checkpoint_store::garbage_collect_with`), then the
//! record: in between it stands with no heads, and the next `gc` drops it.

use super::*;

use checkpoint_format::parse_iso_ms_utc;
use checkpoint_fs::ntfs::same_path;
use checkpoint_history::StoreReader;

/// A removed worktree past its time.
#[derive(Debug, Clone)]
pub struct Expiring {
    pub record: Record,
    /// Every head with saves of it. Empty: they are gone, or there were none.
    pub heads: Vec<String>,
    /// The last save, and when it was made.
    pub last_save: Option<(String, String)>,
}

/// When the checkpoint `id` was made.
pub(crate) fn made_at(reader: &StoreReader, id: &str) -> Option<String> {
    let id = checkpoint_format::RecordId::new(id).ok()?;
    let read = reader.records.read(&id);
    Some(read.ok()?.ts()?.to_owned())
}

impl Registry {
    /// Is it proved that the worktree of `record` has been gone for more than `days`?
    /// Only in the plain case: one of the repository that this store is in the folder
    /// of, where both have always been. All else keeps its saves: what is missing or
    /// cannot be told, and what was moved or copied.
    fn is_over(&self, record: &Record, days: u64, now_ms: f64) -> Option<bool> {
        let worktree = record.worktree.as_ref()?;
        let removed_at = parse_iso_ms_utc(worktree.removed_at.as_deref()?)?;
        // Else the clock was wrong at one of these times.
        let is_before = |at: &String| parse_iso_ms_utc(at).is_some_and(|at| at <= removed_at);
        let (store, own) = (Path::new(record.store.as_deref()?), self.real());
        // `protect`, which says how long they are kept, takes no other store.
        let git = crate::policy::store_project_dir(&own)?.join(".git");
        let of_git = Path::new(worktree.git_dir.as_deref()?).parent()?;
        let is_plain = record.state == STATE_REMOVED
            && now_ms - removed_at as f64 > days as f64 * 86_400_000.0
            && [&record.created_at, &record.last_seen_at]
                .into_iter()
                .chain(&record.released_at)
                .all(is_before)
            && (store.is_absolute() && same_path(store, &own))
            && (of_git.is_absolute() && same_path(of_git, &git.join("worktrees")));
        let record = record.clone();
        let look = move || is_nowhere(&record, &git);
        is_plain.then(|| owner::in_time(look))?
    }

    /// The removed worktrees whose saves `gc` lets go of at `now_ms`, by the
    /// setting of the store as it is now.
    pub fn expiring(&self, now_ms: f64) -> Result<Vec<Expiring>, CheckpointError> {
        let mut records = self.list()?.records;
        records.retain(|record| record.state == STATE_REMOVED);
        if records.is_empty() {
            return Ok(Vec::new());
        }
        let authority = PlatformRootedDir::open(&self.store)?;
        let config = checkpoint_store::upgrade::read_config(&self.store, &authority)?;
        let Some(days) = config.removed_worktree_days(&self.store.to_string_lossy())? else {
            return Ok(Vec::new());
        };
        records.retain(|record| self.is_over(record, days, now_ms) == Some(true));
        let reader = StoreReader::new(&self.store);
        let all = reader.heads.list();
        let all = all.map_err(|error| error.into_checkpoint("list the heads of worktrees"))?;
        let found = records
            .into_iter()
            .map(|record| expiry(&reader, &all, record));
        Ok(found.flatten().collect())
    }

    /// The workspaces whose tree is not known to be reclaimed, whatever the stamp on
    /// their head says: `gc` does not close it for its age (HAZARDS H218). A removed
    /// worktree is one: [`Self::expiring`] says when its saves go. So is a `damaged`
    /// one: its rescue is not whole, and a person has to look at what is left.
    pub fn not_reclaimed(&self) -> Result<Vec<String>, CheckpointError> {
        let gone = [STATE_RECLAIMED, STATE_RECYCLED];
        let all = self.list()?;
        let records = all.records.into_iter();
        let records = records.filter(|record| !gone.contains(&record.state.as_str()));
        let damaged = all.damaged.iter().filter_map(|damaged| {
            let name = Path::new(&damaged.file).file_stem()?.to_str()?;
            Some(name.to_owned())
        });
        Ok(records.map(|r| r.workspace_id).chain(damaged).collect())
    }

    /// After a `gc`: drop the records of which no save is left. One that a command is
    /// at work on waits for the next `gc`, and so do all while another has the lock.
    pub fn drop_expired(&self, now_ms: f64) -> Result<(), CheckpointError> {
        if self.expiring(now_ms)?.is_empty() {
            return Ok(());
        }
        checkpoint_format::seam::pause_point("ws-expiry:heads-gone-before-records");
        let dropped = self.locked("gc", || {
            for gone in self.expiring(now_ms)? {
                let id = &gone.record.workspace_id;
                match self.no_run_on(id) {
                    Ok(_runs) if gone.heads.is_empty() => self.remove_record(id)?,
                    _ => {}
                }
            }
            Ok(())
        });
        match dropped {
            Err(err) if err.code.starts_with("lock/") => Ok(()),
            dropped => dropped,
        }
    }
}

/// Is the worktree of `record` neither at its path nor known to the repository `git`?
/// Not told where a disk is not attached, or while a worktree there has no id.
fn is_nowhere(record: &Record, git: &Path) -> bool {
    let (tree, worktrees) = (Path::new(&record.path), git.join("worktrees"));
    let is_another = |id: Option<String>| id.is_some_and(|id| id != record.workspace_id);
    let has_another = |name| {
        let id = worktree::read_id(&worktrees.join(name));
        id.is_ok_and(is_another)
    };
    let there = || worktree::linked(tree).ok().flatten();
    let is_folder = |path: &Path| std::fs::symlink_metadata(path).map(|there| there.is_dir());
    let names = match is_folder(&worktrees) {
        Ok(true) => crate::staging::listed(&worktrees).ok().flatten(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(Vec::new()),
        _ => None,
    };
    tree.is_absolute()
        && is_folder(git).is_ok_and(|is| is)
        && owner::not_attached(tree, &owner::Mounts::default()).is_none()
        && names.is_some_and(|names| names.into_iter().all(has_another))
        && (crate::staging::gone(tree) || is_another(there().and_then(|git| git.id)))
}

/// The saves of `record`. `None`: somebody did something with one of its heads after
/// it was removed, or that cannot be told. Then they are more than its saves.
fn expiry(reader: &StoreReader, all: &[JsonValue], record: Record) -> Option<Expiring> {
    let id = record.workspace_id.as_str();
    let removed_at = record.worktree.as_ref()?.removed_at.as_deref()?;
    let removed_at = parse_iso_ms_utc(removed_at)?;
    let is_before = |at: &str| parse_iso_ms_utc(at).is_some_and(|at| at <= removed_at);
    let mut heads = Vec::new();
    let mut last_save: Option<(String, String)> = None;
    for head in all.iter().filter_map(JsonValue::as_object) {
        let text = |key: &str| records::text_or_null(head, key).ok();
        let (name, of) = (text("name")??, text("workspace")?);
        let (name, of) = (name.as_str(), of.as_deref());
        if name != id && of != Some(id) {
            continue;
        }
        let is_unset = |key| matches!(head.get(key), None | Some(JsonValue::Bool(false)));
        // A save that was stopped has not said yet whose the head is.
        let is_its = of.unwrap_or(name) == id
            && text("forked_from")?.is_none()
            && is_unset("promoted")
            // On its own head a stamp is what ckpt 0.1.1 left of a reclaim (H218).
            && (name == id || is_unset("rescue"))
            && is_before(&text("created_at")??)
            && is_before(&text("updated_at")??);
        let saved = text("checkpoint_id")??;
        let at = made_at(reader, &saved)?;
        if !is_its || !is_before(&at) {
            return None;
        }
        heads.push(name.to_owned());
        if last_save.as_ref().is_none_or(|(_, last)| *last < at) {
            last_save = Some((saved, at));
        }
    }
    Some(Expiring {
        record,
        heads,
        last_save,
    })
}
