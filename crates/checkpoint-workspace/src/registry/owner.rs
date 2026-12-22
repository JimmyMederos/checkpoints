//! Whose workspace a record is.
//!
//! Records have absolute paths, so the records in a copy of a project
//! (`cp -a proj copy`, or a copied `.checkpoints`) name the trees, the trash,
//! the containers and the repository of the project that was copied. Every verb
//! that changes a workspace or runs in one asks here first, and once more under
//! the store lock (HAZARDS H199).
//!
//! What tells them apart is the store that the workspace was made for: the
//! marker in its tree names it, wherever that tree is now (in place, in the
//! trash, in the container of a restore), and so does the record itself, for
//! when there is no tree. A store is compared by the directory it is, never by
//! how its path is spelled.
//!
//! Only files are read: Git is not asked, so a repository that it refuses to read
//! locks nobody out. A workspace that cannot be told is its owner's to name with
//! `ws adopt`, in every state ([`Registry::claim`]).

use super::*;

use std::io::Read as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use checkpoint_fs::ntfs::{real_path, same_path};
use checkpoint_fs::Existing;

/// Whose workspace a record of this store is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    /// This project's: made here, or the project was moved here since (the
    /// store it was made for is not there any more, or does not know it).
    Ours,
    /// The project's whose store is this one, which is there and has the
    /// workspace's record. Only where the marker or the record names that store:
    /// `ws forget` deletes on this answer.
    Another(PathBuf),
    /// It was made for this store, or may have been, and whether that is there
    /// could not be found out.
    Unknown { store: Option<PathBuf>, why: String },
}

/// How long one look may take, and all those together that took longer.
const ONE_LOOK: std::time::Duration = std::time::Duration::from_secs(10);
const ALL_LOOKS: std::time::Duration = std::time::Duration::from_secs(30);

/// Run `look`, which follows paths that other disks and other computers are
/// behind, for a limited time: such a call can hang for as long as they do not
/// answer, and the store lock may be held. `None`: no answer. Its thread is then
/// left to itself; it changes nothing.
pub(super) fn in_time<T: Send + 'static>(look: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let left = ALL_LOOKS.saturating_sub(std::time::Duration::from_millis(
        SPENT.load(Ordering::SeqCst),
    ));
    let limit = ONE_LOOK
        .min(left)
        .max(std::time::Duration::from_millis(200));
    in_time_of(limit, look)
}

static SPENT: AtomicU64 = AtomicU64::new(0);

fn in_time_of<T: Send + 'static>(
    limit: std::time::Duration,
    look: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tell, told) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .spawn(move || {
            let _ = tell.send(look());
        })
        .ok()?;
    let answer = told.recv_timeout(limit).ok();
    if answer.is_none() {
        SPENT.fetch_add(limit.as_millis() as u64, Ordering::SeqCst);
    }
    answer
}

fn no_answer(at: &Path) -> String {
    let at = at.display();
    format!("the disk or the computer that has {at} did not answer in time")
}

/// What one store that is named for a workspace is to the store that asks.
pub(crate) enum Named {
    This,
    Another,
    /// One is there that has no record of the workspace: a project that was made
    /// where this one was before it was moved, or the one that this is a copy of,
    /// which is done with it. Either way nobody but this project has it.
    Unaware,
    /// It is not there.
    Gone,
    Unknown(String),
}

/// Do both paths lead to one directory? `None`: they have one device and inode
/// number, and that cannot be told.
///
/// The number alone is no proof on Linux: overlayfs without `xino` can give one
/// to two directories, and a deletion may rest on the answer. A directory that has
/// two real paths is reached through two mounts (a bind mount), and the mount table
/// leads both to one place. macOS and Windows number every directory of a volume
/// once.
pub(crate) fn same_directory(a: &Path, b: &Path) -> Option<bool> {
    if same_path(a, b) {
        return Some(true);
    }
    let (Ok(one), Ok(other)) = (PlatformRootedDir::open(a), PlatformRootedDir::open(b)) else {
        return Some(false);
    };
    if one.identity() != other.identity() {
        return Some(false);
    }
    #[cfg(target_os = "linux")]
    {
        let (a, b) = (real_path(a).ok()?, real_path(b).ok()?);
        // (A folder of ext4 can be one that folds case.)
        if let (Some(a), Some(b)) = (a.to_str(), b.to_str()) {
            if a.to_lowercase() == b.to_lowercase() {
                return Some(true);
            }
        }
        let mounts = (one.mount_id().ok()??, other.mount_id().ok()??);
        let table = std::fs::read("/proc/self/mountinfo").ok()?;
        one_place(&table, (mounts.0, &a), (mounts.1, &b))
    }
    #[cfg(not(target_os = "linux"))]
    Some(true)
}

/// Are these two real paths, each with the mount it goes through, one directory?
#[cfg(target_os = "linux")]
fn one_place(table: &[u8], a: (u64, &Path), b: (u64, &Path)) -> Option<bool> {
    let place = |(mount, path)| checkpoint_fs::mounts::place_in(table, mount, path);
    Some(place(a)? == place(b)?)
}

/// `path` from the root, with the links on the way to it followed as far as it is
/// there: as a record has the path of a folder that is gone.
fn resolved_if_gone(path: &Path) -> PathBuf {
    let whole = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let resolved = whole.ancestors().find_map(|above| {
        let mut real = real_path(above).ok()?;
        real.extend(whole.strip_prefix(above).ok()?);
        Some(real)
    });
    resolved.unwrap_or(whole)
}

fn absent(err: &std::io::Error) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    matches!(err.kind(), NotFound | NotADirectory)
}

/// The store that the marker in the tree `tree` names, when it is a marker of
/// one of the workspaces `ids`. `Ok(None)`: no tree, no marker, another
/// workspace's, or one that names no store.
fn named_by_marker(tree: &Path, ids: &[&str]) -> Result<Option<PathBuf>, CheckpointError> {
    if std::fs::symlink_metadata(tree).is_err_and(|err| absent(&err)) {
        return Ok(None);
    }
    let dir = match PlatformRootedDir::open(tree) {
        Ok(dir) => dir,
        Err(err) if err.code == "ENOENT" || err.code == "ENOTDIR" => return Ok(None),
        Err(err) => return Err(err),
    };
    Ok(marker_store(&dir)?
        .filter(|(marker, _)| ids.contains(&marker.workspace_id.as_str()))
        .and_then(|(_, store)| store))
}

/// The marker in the open tree `dir`, and the store it names.
pub(super) fn marker_store(
    dir: &PlatformRootedDir,
) -> Result<Option<(Marker, Option<PathBuf>)>, CheckpointError> {
    let bytes = dir.read_file_bounded(MARKER_FILE, MARKER_BUDGET)?;
    Ok(bytes.as_deref().and_then(parsed))
}

fn parsed(bytes: &[u8]) -> Option<(Marker, Option<PathBuf>)> {
    let store = || {
        let value = parse_json_bytes(bytes).ok()?;
        let store = PathBuf::from(value.as_object()?.get("store")?.as_str()?);
        // One of another system (WSL and Windows) says nothing here.
        store.is_absolute().then_some(store)
    };
    Marker::parse(bytes).map(|marker| (marker, store()))
}

/// Every place where the tree of `record` can be.
fn trees(record: &Record) -> Vec<PathBuf> {
    let mut trees = vec![PathBuf::from(&record.path)];
    if let Some(info) = &record.reclaim {
        trees.push(PathBuf::from(&info.trash_path));
    }
    if let Some(op) = record.restore.as_ref().filter(|op| op.in_progress()) {
        trees.push(PathBuf::from(&op.target));
        let containers = op.staging.iter().chain(&op.staging_left);
        trees.extend(containers.map(|path| Path::new(path).join("tree")));
    }
    if let Some(staging) = record.create.as_ref().and_then(|c| c.staging.as_ref()) {
        trees.push(Path::new(staging).join("tree"));
    }
    trees
}

/// The stores of the projects whose repository `record` is registered in: what
/// is left to ask when neither a marker nor the record names one (a record
/// that ckpt 0.1.0 wrote, with the tree gone).
fn stores_of_its_repository(record: &Record) -> Vec<PathBuf> {
    let reclaim = record.reclaim.as_ref();
    let restore = record.restore.as_ref();
    let recorded = [
        reclaim.and_then(|i| i.git.as_ref()?.common_dir.as_deref()),
        reclaim.and_then(|i| Some(i.vcs_cleanup.as_ref()?.common_dir.as_str())),
        restore.and_then(|op| {
            op.from_reclaim
                .as_ref()?
                .git
                .as_ref()?
                .common_dir
                .as_deref()
        }),
        record.create.as_ref().map(|c| c.common_dir.as_str()),
        record.recycle.as_ref().map(|r| r.common_dir.as_str()),
    ];
    let commons: BTreeSet<&Path> = recorded.into_iter().flatten().map(Path::new).collect();
    let mut projects: BTreeSet<PathBuf> = BTreeSet::new();
    for common in commons.into_iter().filter(|common| common.is_absolute()) {
        projects.extend(common.parent().map(Path::to_path_buf));
        // Its linked worktrees can be projects too.
        let worktrees = common.join("worktrees");
        let entries = crate::staging::listed(&worktrees).ok().flatten();
        for entry in entries.into_iter().flatten() {
            let entry = worktrees.join(entry);
            let gitdir = entry.join("gitdir");
            let read = checkpoint_fs::wait_limit::bounded(|| std::fs::read_to_string(&gitdir));
            let Ok(dotgit) = read else {
                continue;
            };
            // From the entry, where Git writes them relative.
            let dotgit = entry.join(dotgit.trim_end());
            projects.extend(dotgit.parent().map(Path::to_path_buf));
        }
    }
    let store = |project: PathBuf| project.join(".checkpoints");
    projects.into_iter().map(store).collect()
}

/// The paths that can have been written down as `text`, where that has
/// [`char::REPLACEMENT_CHARACTER`] for what was not UTF-8.
fn written_as(text: &Path) -> Vec<PathBuf> {
    let mut found = vec![PathBuf::new()];
    for part in text.components() {
        let name = part.as_os_str().to_string_lossy().into_owned();
        found = if name.contains(char::REPLACEMENT_CHARACTER) {
            let entries = |dir: &PathBuf| crate::staging::listed(dir).ok().flatten();
            let fits = |dir: PathBuf| {
                let names = entries(&dir).into_iter().flatten();
                let names = names.filter(|entry| entry.to_string_lossy() == name);
                names.map(|entry| dir.join(entry)).collect::<Vec<_>>()
            };
            found.into_iter().flat_map(fits).collect()
        } else {
            found.into_iter().map(|dir| dir.join(part)).collect()
        };
    }
    found
}

impl Registry {
    /// This store as its markers and records name it.
    pub(super) fn real(&self) -> PathBuf {
        real_path(&self.store).unwrap_or_else(|_| self.store.clone())
    }

    /// What the store `named`, which the workspace `id` was made for, is to
    /// this one.
    fn named(&self, named: &Path, id: &str, mounts: &Mounts) -> Named {
        let text = named.to_string_lossy();
        if !text.contains(char::REPLACEMENT_CHARACTER) {
            return self.named_at(named, id, mounts);
        }
        // A path that is not UTF-8 was written down as one that two folders can
        // have. It is the one that fits, when only one does.
        let mut fits: BTreeSet<PathBuf> = written_as(named).into_iter().collect();
        let real = self.real();
        if real.to_string_lossy() == text {
            fits.insert(real);
        }
        let (mut here, mut other) = (false, false);
        for store in fits {
            match self.named_at(&store, id, mounts) {
                Named::This => here = true,
                Named::Another => other = true,
                Named::Gone | Named::Unaware => {}
                unknown => return unknown,
            }
        }
        match (here, other) {
            (true, false) => Named::This,
            (false, true) => Named::Another,
            _ => Named::Unknown(format!(
                "its path is not UTF-8, and which folder was written down as {text} is not known"
            )),
        }
    }

    /// [`Self::named`] for a look from outside of here, which ends in time.
    pub(crate) fn ask(&self, named: &Path, id: &str) -> Named {
        let asks = (self.clone(), named.to_path_buf(), id.to_owned());
        let is = in_time(move || asks.0.named(&asks.1, &asks.2, &Mounts::default()));
        is.unwrap_or_else(|| Named::Unknown(no_answer(named)))
    }

    /// Does `named` lead to this store, also by another path (a link, a bind
    /// mount)?
    pub(crate) fn is_at(&self, named: &Path) -> bool {
        same_path(named, &self.real()) || matches!(self.ask(named, ""), Named::This)
    }

    /// [`Self::named`] of a path that says what it is.
    fn named_at(&self, named: &Path, id: &str, mounts: &Mounts) -> Named {
        let shown = named.display();
        if same_path(&self.real(), named) {
            return Named::This;
        }
        match same_directory(named, &self.store) {
            Some(true) => return Named::This,
            Some(false) => {}
            None => {
                return Named::Unknown(format!(
                    "{shown} and this project's store have the same number on their disk, and the \
                     system does not say whether they are one folder"
                ))
            }
        }
        match std::fs::metadata(named) {
            Ok(meta) if !meta.is_dir() => return Named::Gone,
            Ok(_) => {}
            Err(err) if !absent(&err) => {
                return Named::Unknown(format!("{shown} cannot be looked at ({err})"))
            }
            Err(_) => {
                return match not_attached(named, mounts) {
                    Some(why) => Named::Unknown(why),
                    None => Named::Gone,
                }
            }
        }
        // Whether the record can be read does not matter: it has one.
        let has = PlatformRootedDir::open(named).and_then(|dir| dir.metadata(&Self::rel(id)));
        match has {
            Ok(Some(_)) => Named::Another,
            Ok(None) => Named::Unaware,
            Err(err) if err.code == "ENOENT" || err.code == "ENOTDIR" => Named::Unaware,
            Err(err) => Named::Unknown(format!("{shown} cannot be read ({})", err.message)),
        }
    }

    /// Whose workspace is `record`, a record of this store? Writes nothing.
    ///
    /// A marker that is there is believed before the record, which a project
    /// takes with it when it is copied. A store that is gone says that the
    /// project was moved, so what is asked next decides, and with nothing left
    /// to ask the workspace is this project's.
    pub fn owner(&self, record: &Record) -> Owner {
        self.owner_with(record, &Arc::default())
    }

    /// The stores of [`Self::other_store`] for each of `records`.
    pub fn other_stores(&self, records: &[Record]) -> Vec<Option<PathBuf>> {
        let other = |owner| match owner {
            Owner::Another(store) => Some(store),
            Owner::Ours | Owner::Unknown { .. } => None,
        };
        self.owners(records).into_iter().map(other).collect()
    }

    /// [`Self::owner`] of each of `records`.
    pub fn owners(&self, records: &[Record]) -> Vec<Owner> {
        let mounts = Arc::default();
        let owner = |record| self.owner_with(record, &mounts);
        records.iter().map(owner).collect()
    }

    fn owner_with(&self, record: &Record, mounts: &Arc<Mounts>) -> Owner {
        let asks = (self.clone(), record.clone(), Arc::clone(mounts));
        in_time(move || asks.0.look_up(&asks.1, &asks.2)).unwrap_or_else(|| {
            let store = record.store.as_ref().map(PathBuf::from);
            let at = store.as_deref().unwrap_or(Path::new(&record.path));
            let why = no_answer(at);
            Owner::Unknown { store, why }
        })
    }

    fn look_up(&self, record: &Record, mounts: &Mounts) -> Owner {
        let mut ids = vec![record.workspace_id.as_str()];
        ids.extend(record.recycle.as_ref().map(|r| r.into_id.as_str()));
        let mut unknown: Option<(Option<PathBuf>, String)> = None;
        let mut named_at_all = false;
        let mut another = None;
        for tree in trees(record) {
            match named_by_marker(&tree, &ids) {
                // Without one, the repository that has the tree as a worktree can say
                // that it is another project's, but not that it is this one's: a
                // copy that Git was made to repair has the worktree too.
                Ok(None) => {
                    let store = worktree::by_id(&tree).map(|(store, _)| store);
                    another = another.or(store.filter(|store| {
                        let is = self.named(store, &record.workspace_id, mounts);
                        matches!(is, Named::Another)
                    }));
                }
                Err(err) => {
                    let why = format!(
                        "the marker in {} cannot be read ({})",
                        tree.display(),
                        err.message
                    );
                    unknown.get_or_insert((None, why));
                }
                Ok(Some(store)) => {
                    named_at_all = true;
                    match self.named(&store, &record.workspace_id, mounts) {
                        Named::This => return Owner::Ours,
                        Named::Another => another = another.or(Some(store)),
                        Named::Gone | Named::Unaware => {}
                        Named::Unknown(why) => unknown = Some((Some(store), why)),
                    }
                }
            }
        }
        if let Some(store) = another {
            return Owner::Another(store);
        }
        let begun_by = record.create.as_ref().and_then(|c| c.store.as_deref());
        let recorded = [record.store.as_deref(), begun_by];
        for store in recorded.into_iter().flatten().map(PathBuf::from) {
            if !store.is_absolute() {
                continue;
            }
            named_at_all = true;
            match self.named(&store, &record.workspace_id, mounts) {
                // Also where the marker names one that cannot be looked at: the
                // record has this one's name from a time when that was settled,
                // or from its owner ([`Self::claim`]).
                Named::This => return Owner::Ours,
                Named::Gone | Named::Unaware => {}
                Named::Another => return Owner::Another(store),
                Named::Unknown(why) => unknown = Some((Some(store), why)),
            }
        }
        if let Some((store, why)) = unknown {
            return Owner::Unknown { store, why };
        }
        if named_at_all {
            return Owner::Ours;
        }
        match self.by_its_repository(record, mounts) {
            Ok(()) => Owner::Ours,
            Err((store, why)) => Owner::Unknown {
                store: Some(store),
                why,
            },
        }
    }

    /// [`Self::owner`] of a record that no store is named for: `Err` with the store
    /// that has it too, and why it cannot be told. A guess, so it never says that
    /// the workspace is another's. A copy of a project looks the same here as the
    /// project itself whose store is in a folder of the repository, or outside of
    /// it, when there is a copy of that store in the repository.
    fn by_its_repository(&self, record: &Record, mounts: &Mounts) -> Result<(), (PathBuf, String)> {
        let mut unknown = Ok(());
        for store in stores_of_its_repository(record) {
            match self.named(&store, &record.workspace_id, mounts) {
                Named::This | Named::Gone | Named::Unaware => {}
                Named::Another => {
                    let why = format!(
                        "{} has a record of it too, in the repository that it was registered in, \
                         and an older ckpt did not write down whose it is",
                        store.display()
                    );
                    return Err((store, why));
                }
                Named::Unknown(why) => unknown = Err((store, why)),
            }
        }
        unknown
    }

    /// The store of the project that `record` is a workspace of, when that is
    /// not this one's.
    pub fn other_store(&self, record: &Record) -> Option<PathBuf> {
        match self.owner(record) {
            Owner::Another(store) => Some(store),
            Owner::Ours | Owner::Unknown { .. } => None,
        }
    }

    /// For what changes the workspace `record` or runs in it: refuse
    /// `ws/other-store` when it is another project's.
    pub fn refuse_anothers(&self, record: &Record) -> Result<(), CheckpointError> {
        match self.owner(record) {
            Owner::Another(store) => Err(self.anothers(record, &store)),
            Owner::Ours | Owner::Unknown { .. } => Ok(()),
        }
    }

    /// For what deletes: [`Self::refuse_anothers`], and `ws/cannot-tell` when
    /// whose workspace it is cannot be told.
    pub fn refuse_unless_ours(&self, record: &Record) -> Result<(), CheckpointError> {
        match self.owner(record) {
            Owner::Ours => Ok(()),
            Owner::Another(store) => Err(self.anothers(record, &store)),
            Owner::Unknown { store, why } => Err(self.cannot_tell_whose(record, store, &why)),
        }
    }

    /// `ws adopt` of `given`, where whose a workspace is cannot be told, and no
    /// folder can be adopted for it: it is being reclaimed, restored or recycled,
    /// or its folder is gone. The owner says that it is this project's. Its record
    /// says so from now on, and nothing else is changed. `given` is its path or,
    /// also for one that is reclaimed, its id. `None`: there is no such workspace.
    pub fn claim(&self, given: &Path) -> Result<Option<AdoptOutcome>, CheckpointError> {
        let asked = given.to_path_buf();
        let looked = in_time(move || {
            let is_there = std::fs::symlink_metadata(&asked).is_ok();
            (resolved_if_gone(&asked), is_there)
        });
        let (path, is_there) = looked.unwrap_or_else(|| (given.to_path_buf(), true));
        let stopped = |record: &Record| {
            let at = Path::new(&record.path);
            let by_id = !is_there && given.as_os_str() == record.workspace_id.as_str();
            let no_folder = || {
                let at = at.to_path_buf();
                let is_one = in_time(move || {
                    std::fs::metadata(&at).is_ok_and(|meta| meta.is_dir())
                        && named_by_marker(&at, &[]).is_ok()
                });
                is_one != Some(true)
            };
            let claimable = || match record.state.as_str() {
                STATE_READY => no_folder(),
                STATE_CREATING => record.recycled_from.is_some(),
                state => !is_history(state) || !is_there,
            };
            // The path first: nothing is asked of another workspace.
            (by_id || same_path(at, given) || same_path(at, &path))
                && claimable()
                && matches!(self.owner(record), Owner::Unknown { .. })
        };
        let mut claimed = None;
        for record in self.list()?.records.into_iter().filter(stopped) {
            let (record, ()) = self.update("ws-adopt", &record.workspace_id, |record| {
                self.name_store(record);
                Ok(())
            })?;
            claimed = claimed.or(Some(record));
        }
        Ok(claimed.map(|record| AdoptOutcome {
            record,
            kind: AdoptKind::Claimed,
            git_excluded: None,
            named_streams: None,
            changeable_by: None,
        }))
    }

    /// The folder `tree` has `marker`, which names the store `named`. Refuse
    /// to take it from the project of that store, where it is a workspace. A
    /// copy of the workspace's folder is nobody's. One that cannot be told is for
    /// its owner to say, which is a project that has a record of it: `known`.
    pub(super) fn refuse_anothers_tree(
        &self,
        marker: &Marker,
        named: &Path,
        tree: &str,
        known: bool,
    ) -> Result<(), CheckpointError> {
        let (here, id) = (self.clone(), marker.workspace_id.clone());
        let (store, at) = (named.to_path_buf(), PathBuf::from(tree));
        // All of it in time, for it is the other project's disk: whether it is
        // that one's, and the name it has there.
        let looked = in_time(move || {
            match here.named(&store, &id, &Mounts::default()) {
                Named::Another => {}
                Named::Unknown(why) => return Err(why),
                Named::This | Named::Unaware | Named::Gone => return Ok(None),
            }
            let listing = Registry::open(&store).list().ok();
            let mut records = listing.into_iter().flat_map(|listing| listing.records);
            let theirs = records.find(|r| r.workspace_id == id);
            let copied = |r: &Record| {
                is_history(&r.state)
                    || (same_directory(Path::new(&r.path), &at) == Some(false)
                        && liveness(r).is_ok())
            };
            if theirs.as_ref().is_some_and(copied) {
                return Ok(None);
            }
            Ok(Some(theirs.map_or(id, |r| r.name)))
        });
        let name = match looked.unwrap_or_else(|| Err(no_answer(named))) {
            Ok(None) => return Ok(()),
            Ok(Some(name)) => name,
            Err(_) if known => return Ok(()),
            Err(why) => return Err(unknown_tree(marker, Path::new(tree), named, &why)),
        };
        Err(refusal(
            "ws/other-store",
            format!(
                "{tree} is the workspace {name} of another project, whose store {} is there and \
                 has it. Nothing was changed",
                named.display()
            ),
            detail([
                ("path", JsonValue::from(tree)),
                (
                    "workspace_id",
                    JsonValue::from(marker.workspace_id.as_str()),
                ),
                ("store", JsonValue::from(named.to_string_lossy().as_ref())),
            ]),
        ))
    }

    /// For every change of a record, under the store lock:
    /// [`Self::refuse_anothers`], and one that is this store's says so from here
    /// on. Nothing is written down of one that cannot be told. `true`: it is this
    /// store's.
    pub(crate) fn settle_owner(&self, record: &mut Record) -> Result<bool, CheckpointError> {
        match self.owner(record) {
            Owner::Another(store) => Err(self.anothers(record, &store)),
            Owner::Ours => {
                self.name_store(record);
                Ok(true)
            }
            Owner::Unknown { .. } => Ok(false),
        }
    }

    /// The first act of every verb that deletes or moves something of the
    /// workspaces `ids`, also of one that goes on with what was stopped: whose
    /// they are, asked under the store lock, before anything is made, unlocked,
    /// renamed or deleted. The lock is not held over the work: a project that
    /// comes back after this is not seen (HAZARDS H199).
    pub(crate) fn gate(&self, ids: &[&str]) -> Result<(), CheckpointError> {
        self.gate_with(ids, |record| self.refuse_unless_ours(record))
    }

    /// [`Self::gate`] of a `ws new` that goes on or is let go of. What it deletes
    /// is ckpt's own, half made, so one that cannot be told is let through: both
    /// can make it again.
    pub(crate) fn gate_new(&self, id: &str) -> Result<(), CheckpointError> {
        self.gate_with(&[id], |record| self.refuse_anothers(record))
    }

    fn gate_with(
        &self,
        ids: &[&str],
        ask: impl Fn(&Record) -> Result<(), CheckpointError>,
    ) -> Result<(), CheckpointError> {
        checkpoint_format::seam::pause_point("ws-owner:before-gate");
        self.with_store_lock("ws-owner", || {
            let records = self.list()?.records;
            let mut asked = records
                .iter()
                .filter(|record| ids.contains(&record.workspace_id.as_str()));
            asked.try_for_each(&ask)
        })
    }

    /// The marker in the tree of `record`, which is ready and this store's
    /// ([`Self::settle_owner`]), names the store that the project had before it was
    /// moved: from here on it names this one, so that what is run inside the tree
    /// finds its project. Best effort: without it every verb still works from the
    /// project. Looked at in time, and written only where it has to be: a write is
    /// not given up half way, so one to a disk that hangs is waited for.
    pub(super) fn heal_marker(&self, record: &Record) {
        let (here, record) = (self.clone(), record.clone());
        let stale = in_time(move || {
            let dir = PlatformRootedDir::open(Path::new(&record.path)).ok()?;
            let found = dir.read_file_bounded(MARKER_FILE, MARKER_BUDGET).ok()??;
            let (marker, named) = parsed(&found)?;
            let its_own = marker.workspace_id == record.workspace_id
                && marker.marker_nonce == record.marker_nonce;
            // One that leads here by another path (a bind mount) is not stale.
            let is = here.named(&named?, &record.workspace_id, &Mounts::default());
            let stale = its_own && !matches!(is, Named::This | Named::Another);
            stale.then_some((dir, found, marker))
        });
        let Some(Some((dir, found, marker))) = stale else {
            return;
        };
        let still = |existing: Existing<'_>| {
            let mut now = Vec::new();
            let read = match existing {
                Existing::File(file) => {
                    std::io::Read::take(file, MARKER_BUDGET.bytes + 1).read_to_end(&mut now)
                }
                _ => return Err(refusal("ws/busy", "no file", JsonObject::new())),
            };
            if read.is_ok() && now == found {
                Ok(())
            } else {
                Err(refusal("ws/busy", "changed", JsonObject::new()))
            }
        };
        if let Ok(bytes) = marker.to_bytes(&self.real()) {
            let options = PublishOptions::DURABLE;
            let _ = dir.durable_write_replacing(MARKER_FILE, &bytes, None, options, &still);
        }
    }

    /// `record` is this store's, and says so: by the path that it has already,
    /// when that leads here. What another mount calls this store may not be there
    /// for who comes next.
    pub(super) fn name_store(&self, record: &mut Record) {
        let has = record.store.as_deref().map(Path::new);
        if !has.is_some_and(|store| self.is_at(store)) {
            record.store = Some(self.real().to_string_lossy().into_owned());
        }
    }

    /// How to get the files of `record`, which is put away or on its way, without
    /// the workspace.
    fn files_here(&self, record: &Record) -> String {
        use checkpoint_reconcile::restore_command::preview_in_store_empty_dir;
        let put_away = [STATE_RESTORING, STATE_QUARANTINED, STATE_HELD];
        let has = is_history(&record.state) || put_away.contains(&record.state.as_str());
        let head = record.rescue_head.as_deref().filter(|_| has);
        head.map_or(String::new(), |head| {
            let back = preview_in_store_empty_dir(&self.store, head);
            let split = forget::split_rescue(record);
            let split = split.map(|parts| format!(". {}", parts.said(&self.store, head)));
            format!(
                " Its saved files can be had from this store too: {back}{}",
                split.unwrap_or_default()
            )
        })
    }

    fn anothers(&self, record: &Record, store: &Path) -> CheckpointError {
        use crate::reclaim::advice;
        let name = &record.name;
        let shown = store.display();
        let files = self.files_here(record);
        refusal(
            "ws/other-store",
            format!(
                "{name} is a workspace of another project, whose store {shown} is there and has \
                 it: this project is a copy of that one, or its store is. Nothing was changed. \
                 Work on {name} from that project (or with {}). Here, make a workspace of this \
                 project's own with `ckpt ws new` and another name; {} drops this project's \
                 record of {name}, and nothing else.{files}",
                advice::code(&format!(
                    "--store={}",
                    advice::quoted(&store.to_string_lossy())
                )),
                advice::forget_command(&self.store, Some(&record.workspace_id), &[]),
            ),
            detail([
                (
                    "workspace_id",
                    JsonValue::from(record.workspace_id.as_str()),
                ),
                ("path", JsonValue::from(record.path.as_str())),
                ("store", JsonValue::from(store.to_string_lossy().as_ref())),
            ]),
        )
    }

    fn cannot_tell_whose(
        &self,
        record: &Record,
        store: Option<PathBuf>,
        why: &str,
    ) -> CheckpointError {
        use crate::reclaim::advice;
        // One that is reclaimed has no folder, and another can be at its path.
        let named = if is_history(&record.state) {
            &record.workspace_id
        } else {
            &record.path
        };
        let adopt = advice::adopt_command(&self.store, named);
        let by_a_mount = store
            .as_deref()
            .filter(|store| DISKS.iter().any(|place| store.starts_with(place)))
            .map_or("", |_| {
                " The workspace was last used through that path: if that was a container's or \
                 another mount of this same project, the same command says so."
            });
        refusal(
            "ws/cannot-tell",
            format!(
                "whether {} is this project's workspace cannot be told: {why}. If this project is \
                 a copy, it is the other one's, and this would change or delete it there. \
                 Nothing was changed. Make that readable (attach its disk, say) and run this \
                 again. Or, if this project is the one it was made in, moved here since, {adopt} \
                 says so, and this goes on.{by_a_mount}{}",
                record.name,
                self.files_here(record)
            ),
            detail([
                (
                    "workspace_id",
                    JsonValue::from(record.workspace_id.as_str()),
                ),
                (
                    "store",
                    store.map_or(JsonValue::Null, |store| {
                        JsonValue::from(store.to_string_lossy().as_ref())
                    }),
                ),
            ]),
        )
    }
}

/// Whether the folder `tree`, whose `marker` names the store `named`, is a
/// workspace of another project cannot be told.
pub(super) fn unknown_tree(
    marker: &Marker,
    tree: &Path,
    named: &Path,
    why: &str,
) -> CheckpointError {
    use crate::reclaim::advice;
    let remove = advice::remove_file(&tree.join(MARKER_FILE).to_string_lossy());
    refusal(
        "ws/cannot-tell",
        format!(
            "{} is marked as the workspace {} of another project, and whether that has it still \
             cannot be told: {why}. Nothing was changed. Make its store {} readable (attach its \
             disk, say) and run this again. If that project is gone for good, remove the marker \
             ({}) and adopt the folder again",
            tree.display(),
            marker.workspace_id,
            named.display(),
            advice::code(&remove)
        ),
        detail([
            ("path", JsonValue::from(tree.to_string_lossy().as_ref())),
            (
                "workspace_id",
                JsonValue::from(marker.workspace_id.as_str()),
            ),
            ("store", JsonValue::from(named.to_string_lossy().as_ref())),
        ]),
    )
}

/// Where a system attaches disks, and where many a container has its mounts.
const DISKS: [&str; 4] = ["/mnt", "/media", "/run/media", "/Volumes"];

/// `path` is not there. Is that because the disk it was on is not attached?
/// Then why that is thought.
#[cfg(windows)]
pub(super) fn not_attached(path: &Path, _mounts: &Mounts) -> Option<String> {
    let root = path.ancestors().last()?;
    std::fs::metadata(root).is_err().then(|| {
        format!(
            "{} is not there, nor is the drive or share it was on",
            path.display()
        )
    })
}

/// See the Windows definition. Where disks are attached, a folder that is
/// missing at the level of the disk says nothing about the folder; and a file
/// system that `/etc/fstab` has may just not be mounted now.
#[cfg(not(windows))]
pub(super) fn not_attached(path: &Path, mounts: &Mounts) -> Option<String> {
    let there = path.ancestors().find(|at| std::fs::metadata(at).is_ok())?;
    let said = |what: String| Some(format!("{} is not there, and {what}", path.display()));
    let (mounted, fstab) = mounts.tables();
    if let Some(place) = DISKS
        .map(Path::new)
        .into_iter()
        .find(|p| path.starts_with(p))
    {
        let below = there.strip_prefix(place).ok();
        let on_a_disk = mounted
            .iter()
            .any(|at| at != place && at.starts_with(place) && there.starts_with(at));
        let empty = || std::fs::read_dir(there).is_ok_and(|mut entries| entries.next().is_none());
        let a_users = |below: &Path| place.ends_with("media") && below.components().count() < 2;
        // macOS has no such table here: an empty folder where a disk was.
        let top = |below: &Path| !cfg!(target_os = "macos") || below.components().count() == 1;
        if below.is_none_or(|below| {
            below.as_os_str().is_empty()
                || (!on_a_disk && (a_users(below) || (top(below) && empty())))
        }) {
            return said(format!(
                "the disk it was on is not at {} now",
                place.display()
            ));
        }
    }
    unmounted(fstab, mounted, path).and_then(|at| {
        said(format!(
            "the file system that /etc/fstab has for {} is not mounted",
            at.display()
        ))
    })
}

/// What is mounted, and what `/etc/fstab` says could be: read when it is first
/// asked, and once for a listing.
#[derive(Default)]
pub(super) struct Mounts(#[cfg(not(windows))] std::sync::OnceLock<(Vec<PathBuf>, Vec<u8>)>);

#[cfg(not(windows))]
impl Mounts {
    fn tables(&self) -> &(Vec<PathBuf>, Vec<u8>) {
        self.0.get_or_init(|| {
            let read = |path: &str| {
                // waits: no, there are no such files on Windows.
                let read = cfg!(target_os = "linux").then(|| std::fs::read(path));
                read.and_then(Result::ok).unwrap_or_default()
            };
            let points = checkpoint_fs::mounts::parse_mountinfo(&read("/proc/self/mountinfo"));
            (points.unwrap_or_default(), read("/etc/fstab"))
        })
    }
}

/// The mount point above `path` that `fstab` has and that is not `mounted`.
#[cfg(not(windows))]
fn unmounted(fstab: &[u8], mounted: &[PathBuf], path: &Path) -> Option<PathBuf> {
    if mounted.is_empty() {
        return None;
    }
    let points = fstab.split(|byte| *byte == b'\n').filter_map(|line| {
        let mut fields = line
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|field| !field.is_empty());
        fields.next().filter(|device| !device.starts_with(b"#"))?;
        let point = checkpoint_fs::mounts::unescape_mount_field(fields.next()?);
        Some(PathBuf::from(String::from_utf8(point).ok()?))
    });
    points
        .filter(|point| point.is_absolute() && point.parent().is_some())
        // Only those above it: what another one leads to can hang.
        .filter(|point| path.starts_with(point))
        .find(|point| {
            // real-path: no, not on Windows, and the mount table has it like this.
            let real = std::fs::canonicalize(point).unwrap_or_else(|_| point.clone());
            !mounted.contains(point) && !mounted.contains(&real)
        })
}

#[cfg(test)]
#[path = "owner/tests.rs"]
mod tests;
