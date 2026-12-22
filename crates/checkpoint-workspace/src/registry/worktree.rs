//! Which of Git's linked worktrees a workspace is (HAZARDS H213).
//!
//! A path does not say it: when a worktree was removed, another one can be made
//! in its place, and `git worktree move` takes one elsewhere. So the workspace's
//! id is written into Git's own folder of the worktree
//! (`<repository>/worktrees/<name>/ckpt-id`), and below it the store. Git does
//! not look at it, leaves it where it is when the worktree moves, and deletes it
//! with the worktree; `git clean -fdx` does not reach it, as it does the marker
//! in the tree.
//!
//! A worktree without an id is the workspace of its path only while its marker
//! says so too, and no id was ever written for that workspace: that is how one
//! that an older ckpt registered, or that `ws new` made, gets its id. Any other
//! is a new one.
//!
//! Anybody can have written the file, and a copy of a repository has it too: it
//! is a hint, and the registry of the store that it names decides ([`by_id`]).

use super::*;

use checkpoint_fs::ntfs::{real_path, same_path};

use crate::register::gitio::read_small;
use crate::saved::load_manifest;
use checkpoint_history::StoreReader;

/// The name of the file with the id, in Git's folder of the worktree.
pub(crate) const ID_FILE: &str = "ckpt-id";

/// What a record knows of the Git worktree that it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorktreeInfo {
    /// Git's folder of it, which has the id.
    pub git_dir: Option<String>,
    /// When it was seen that Git no longer has it ([`STATE_REMOVED`]).
    pub removed_at: Option<String>,
    /// The save before the last one, when the last one has not all of its files:
    /// it can have been made while the worktree was being deleted.
    pub fuller_save: Option<String>,
    /// A save that could not be read, so that this was not compared.
    pub unread_save: Option<String>,
}

impl WorktreeInfo {
    pub(super) fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("git_dir", records::opt(&self.git_dir)),
            ("removed_at", records::opt(&self.removed_at)),
            ("fuller_save", records::opt(&self.fuller_save)),
            ("unread_save", records::opt(&self.unread_save)),
        ]))
    }

    pub(super) fn from_json(value: &JsonValue) -> Option<WorktreeInfo> {
        let o = value.as_object()?;
        let text = |key: &str| o.get(key).and_then(JsonValue::as_str).map(str::to_owned);
        Some(WorktreeInfo {
            git_dir: text("git_dir"),
            removed_at: text("removed_at"),
            fuller_save: text("fuller_save"),
            unread_save: text("unread_save"),
        })
    }
}

/// One of Git's linked worktrees, as its folder in the repository says.
#[derive(Debug, Clone)]
pub(crate) struct Linked {
    /// The file in the tree that leads to `git_dir`.
    dotgit: PathBuf,
    pub git_dir: PathBuf,
    /// The repository's own Git folder.
    pub common: PathBuf,
    pub id: Option<String>,
    /// The store that has the workspace of that id.
    pub store: Option<PathBuf>,
}

/// The linked worktree at `tree`. `None`: it is none, or Git would not find it
/// either. `Err`: its id cannot be read.
pub(crate) fn linked(tree: &Path) -> Result<Option<Linked>, CheckpointError> {
    // Not looked at on Windows yet, where a workspace is what its path says.
    if cfg!(windows) {
        return Ok(None);
    }
    let dotgit = tree.join(".git");
    let found = || {
        let text = read_small(&dotgit).ok()??;
        let named = tree.join(text.trim().strip_prefix("gitdir:")?.trim());
        let common = read_small(&named.join("commondir")).ok()??;
        let common = real_path(&named.join(common.trim())).ok()?;
        let git_dir = crate::restore::git::registration_of(&dotgit, &common)?;
        Some((git_dir, common))
    };
    let Some((git_dir, common)) = found() else {
        return Ok(None);
    };
    let named = read_id(&git_dir).map_err(|why| {
        refusal(
            "ws/cannot-tell",
            format!(
                "which workspace {} is cannot be told: {why}",
                tree.display()
            ),
            detail([("path", JsonValue::from(tree.to_string_lossy().as_ref()))]),
        )
    })?;
    let (id, store) = named.map_or((None, None), |(id, store)| (Some(id), store));
    Ok(Some(Linked {
        dotgit,
        git_dir,
        common,
        id,
        store,
    }))
}

/// The workspace that the worktree at `tree` is by its id, and the store that has
/// it. `None`, as if there were no id, unless the store's registry has the
/// workspace with this very folder of Git's: then it is this worktree, also where
/// Git has moved it.
pub(crate) fn by_id(tree: &Path) -> Option<(PathBuf, Record)> {
    let git = linked(tree).ok()??;
    let store = git.store.clone().filter(|store| store.is_absolute())?;
    let (at, id) = (store.clone(), git.id.clone()?);
    let record = owner::in_time(move || Registry::open(at).read(&id))??;
    let is_it = !is_history(&record.state) && git.is_folder_of(&record);
    is_it.then_some((store, record))
}

/// The file with the id of the worktree at `tree`, where that is of no use: the
/// repository is a copy, say.
pub fn unknown_id(tree: &Path) -> Option<PathBuf> {
    let git = linked(tree).ok()??;
    let file = git.git_dir.join(ID_FILE);
    (git.id.is_some() && by_id(tree).is_none()).then_some(file)
}

/// `path` as the registry has paths: Git can have written one with links in it.
pub(crate) fn resolved(path: &Path) -> PathBuf {
    let real = real_path(path).ok();
    let real = real.or_else(|| crate::restore::git::place_of(path));
    real.unwrap_or_else(|| path.to_path_buf())
}

/// Is `dir` the folder of one of Git's linked worktrees?
pub fn is_linked(dir: &Path) -> bool {
    !matches!(linked(dir), Ok(None))
}

/// The id that Git's folder `git_dir` of a worktree has, and the store it names.
/// `Err`: there is something that says neither, which is not the same as nothing.
fn read_id(git_dir: &Path) -> Result<Option<(String, Option<PathBuf>)>, String> {
    let file = git_dir.join(ID_FILE);
    let named = |text: String| {
        let mut lines = text.lines().map(str::to_owned);
        let id = lines.next()?;
        is_record_file(&format!("{id}.json"))?;
        Some((id, lines.next().map(PathBuf::from)))
    };
    match read_small(&file)? {
        None if crate::staging::gone(&file) => Ok(None),
        text => text.and_then(named).map(Some).ok_or_else(|| {
            format!(
                "{} has no id that ckpt wrote. Without that file the worktree would be a new \
                 workspace",
                file.display()
            )
        }),
    }
}

/// Where Git has the worktree of `record` now, by the id in Git's folder of it.
/// `None`: that folder is gone, or is another worktree's, or no id was ever
/// written for `record`.
pub(crate) fn place_of(record: &Record) -> Result<Option<PathBuf>, CheckpointError> {
    let git_dir = record.worktree.as_ref().and_then(|w| w.git_dir.as_deref());
    let Some(git_dir) = git_dir.map(Path::new) else {
        return Ok(None);
    };
    let found = || {
        if read_id(git_dir)?.is_none_or(|(id, _)| id != record.workspace_id) {
            return Ok(None);
        }
        let dotgit = crate::restore::git::gitdir_of(git_dir);
        let dotgit = dotgit.map(|dotgit| checkpoint_fs::lexical_resolve(&dotgit));
        let tree = dotgit.as_deref().and_then(Path::parent);
        tree.map(|tree| Some(resolved(tree)))
            .ok_or_else(|| format!("{} does not say it", git_dir.display()))
    };
    found().map_err(|why: String| {
        refusal(
            "ws/cannot-tell",
            format!(
                "where Git has the worktree of {} cannot be told: {why}",
                record.name
            ),
            detail([(
                "workspace_id",
                JsonValue::from(record.workspace_id.as_str()),
            )]),
        )
    })
}

impl Linked {
    /// Is `record` known to be this worktree?
    pub(crate) fn is_known_as(&self, record: &Record) -> bool {
        self.id.as_deref() == Some(&record.workspace_id) && self.is_folder_of(record)
    }

    pub(super) fn is_folder_of(&self, record: &Record) -> bool {
        let known = record.worktree.as_ref().and_then(|w| w.git_dir.as_deref());
        known.is_some_and(|known| same_path(Path::new(known), &self.git_dir))
    }

    /// Give the worktree the id of `record`, which says so from now on. The id
    /// first: a record that says there is one, where none is, reads as a
    /// worktree that is gone.
    pub(super) fn identify(
        &self,
        record: &mut Record,
        store: &Path,
    ) -> Result<(), CheckpointError> {
        let named = self.store.as_deref() == Some(store);
        if !named || self.id.as_deref() != Some(&record.workspace_id) {
            let dir = PlatformRootedDir::open(&self.git_dir)?;
            // Git deletes this folder last, and would fail for a file that comes
            // while it does. Then the tree is gone by now.
            if crate::staging::gone(&self.dotgit) {
                return Err(refusal(
                    "ws/no-such-worktree",
                    format!("{} went away", self.dotgit.display()),
                    JsonObject::new(),
                ));
            }
            let text = format!("{}\n{}\n", record.workspace_id, store.display());
            dir.durable_write(ID_FILE, text.as_bytes(), PublishOptions::DURABLE)?;
        }
        record.worktree = Some(WorktreeInfo {
            git_dir: Some(self.git_dir.to_string_lossy().into_owned()),
            ..WorktreeInfo::default()
        });
        Ok(())
    }
}

/// Was an id ever written for `record`?
pub(crate) fn had_id(record: &Record) -> bool {
    record
        .worktree
        .as_ref()
        .is_some_and(|w| w.git_dir.is_some())
}

impl Registry {
    /// `record` is [`STATE_REMOVED`] from now on: the caller has seen that Git no
    /// longer has its worktree, holds the store lock, and writes it.
    pub(crate) fn set_removed(&self, record: &mut Record) {
        let head = crate::reclaim::head_name(&record.workspace_id).to_owned();
        let reader = StoreReader::new(&self.store);
        // A save that was stopped before the record had its head.
        if record.rescue_head.is_none() && reader.heads.exists(&head).unwrap_or(true) {
            record.rescue_head = Some(head);
        }
        let compared = fuller_save(&reader, record);
        let known = record.worktree.take().unwrap_or_default();
        record.state = STATE_REMOVED.to_string();
        record.worktree = Some(WorktreeInfo {
            removed_at: Some(now_iso()),
            unread_save: compared.as_ref().err().cloned(),
            fuller_save: compared.unwrap_or_default(),
            ..known
        });
    }
}

/// The save before the last one of `record`, when it has files that the last one
/// has not. `Err`: the save that cannot be read, so that this is not known.
fn fuller_save(reader: &StoreReader, record: &Record) -> Result<Option<String>, String> {
    let Some(head) = record.rescue_head.as_deref() else {
        return Ok(None);
    };
    let last = reader.resolve(Some(head)).map_err(|_| head.to_owned())?.id;
    // The first save of a workspace can have one of another head before it.
    if record.base_checkpoint.as_deref() == Some(&last) {
        return Ok(None);
    }
    let unread = || last.clone();
    let id = checkpoint_format::RecordId::new(&last).map_err(|_| unread())?;
    let read = reader.records.read(&id).map_err(|_| unread())?;
    let parents = read.parents().ok_or_else(unread)?;
    let Some(before) = parents.first().and_then(JsonValue::as_str) else {
        return Ok(None);
    };
    let then = load_manifest(reader, before).map_err(|_| before.to_owned())?;
    let Ok(now) = load_manifest(reader, &last) else {
        return Ok(Some(before.to_owned()));
    };
    let now: BTreeSet<&str> = now.entries().iter().map(|entry| entry.path()).collect();
    let lost = then.entries().iter().any(|e| !now.contains(e.path()));
    Ok(lost.then(|| before.to_owned()))
}
