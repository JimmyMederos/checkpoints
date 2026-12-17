//! What is in the staging folder of a recycle: ckpt's own copies of the new
//! commit's files, or somebody's work (HAZARDS H201). Every step that reads,
//! places or removes what is there asks this one look, in whatever phase.
//!
//! The rule is the one of a `ws new` that stopped ([`crate::create::work`],
//! H165). ckpt's is a file at a path that it can have staged in that phase,
//! with the commit's bytes or a beginning of them as a power loss leaves it,
//! with no other name and no named stream, and a folder above such a path, all
//! in a container that nobody else can write in. Everything else is somebody's:
//! it is named, and never written over or removed.

use std::cell::OnceCell;

use checkpoint_format::ContentHash;

use super::*;
use crate::create::{cut_short, MOST};

/// Something is in the staging folder that ckpt did not put there.
pub(super) const NOT_STAGED: &str = "ws/recycle-staging-changed";

/// A file that ckpt staged.
#[derive(Debug, Clone, Copy)]
struct Own {
    id: StagedId,
    /// It can be placed as it is: the commit's bytes and mode.
    whole: bool,
}

/// The staging folder, held open, and what is in it, as paths in it.
pub(super) struct Staged {
    pub container: PlatformRootedDir,
    files: BTreeMap<String, Own>,
    /// ckpt's folders, each before what is in it.
    folders: Vec<String>,
    /// What is not shown to be ckpt's.
    pub others: Vec<String>,
}

impl Staged {
    /// The whole files, by their path in the tree: the folder of the container
    /// that one is in, and what it was checked as.
    pub fn whole(&self) -> HashMap<&str, (&str, StagedId)> {
        let whole = self.files.iter().filter(|(_, own)| own.whole);
        whole
            .filter_map(|(rel, own)| {
                let (top, path) = rel.split_once('/')?;
                Some((path, (top, own.id)))
            })
            .collect()
    }

    /// Remove ckpt's files and folders, one by one, as long as each is what the
    /// look found.
    pub fn empty(&self) -> Result<(), CheckpointError> {
        for (rel, own) in &self.files {
            match stat_at(&self.container, rel)? {
                Some((_, now)) if same_id(now, own.id) => {}
                None => continue,
                Some(_) => {
                    return Err(fail(
                        NOT_STAGED,
                        format!("{rel} in the staging folder was changed just now; it was kept"),
                    ))
                }
            }
            remove_own(&self.container, rel, false)?;
        }
        for rel in self.folders.iter().rev() {
            remove_own(&self.container, rel, true)?;
        }
        Ok(())
    }
}

/// A link is known by its target, which is compared: it has no id.
fn same_id(now: StagedId, then: StagedId) -> bool {
    now == then || (then.0.is_none() && now.1 == then.1)
}

/// Is `name` one of the folders that a placing writes files again in?
fn is_refill(name: &str) -> bool {
    name.strip_prefix(REFILL).is_some_and(|id| {
        let digit = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        id.len() == 8 && id.bytes().all(digit)
    })
}

/// The folders above the entry at `path`, the deepest first.
fn above(path: &str) -> impl Iterator<Item = &str> {
    let slashes = path.rmatch_indices('/');
    slashes.map(|(at, _)| &path[..at])
}

/// The named streams that somebody gave the entry `rel` of `dir`, in words.
/// (Only Windows has them.)
fn streams(dir: &PlatformRootedDir, rel: &str) -> Result<Option<String>, CheckpointError> {
    #[cfg(windows)]
    if let Some(names) = dir.unsaved_streams(rel)?.filter(|names| !names.is_empty()) {
        return Ok(Some(names.join(", ")));
    }
    #[cfg(not(windows))]
    let _ = (dir, rel);
    Ok(None)
}

/// What can have been staged.
struct Could<'r> {
    run: &'r Run<'r>,
    entries: HashMap<&'r str, &'r ManifestEntry>,
    /// Every part of the rescue has these as the commit has them, so each stayed
    /// in the tree unless it had another name.
    unchanged: HashSet<&'r str>,
    /// The folders above all the others.
    folders: HashSet<&'r str>,
    tree: OnceCell<Option<PlatformRootedDir>>,
}

impl<'r> Could<'r> {
    fn new(run: &'r Run<'_>) -> Result<Could<'r>, CheckpointError> {
        let entries: HashMap<&str, &ManifestEntry> = {
            let entries = run.checkout.entries().iter();
            entries.map(|entry| (entry.path(), entry)).collect()
        };
        let mut unchanged: HashSet<&str> = entries.keys().copied().collect();
        for part in &run.info().rescue_checkpoints {
            let loaded;
            let rescued = match &run.proof {
                Some(proof) if proof.tip == *part => &proof.manifest,
                _ => {
                    let reader = StoreReader::new(&run.store);
                    loaded = crate::saved::load_manifest(&reader, part).map_err(|why| {
                        fail(
                            "ws/rescue-unverified",
                            format!("the rescue's manifest could not be read: {why}"),
                        )
                    })?;
                    &loaded
                }
            };
            let held: HashMap<&str, &ManifestEntry> = {
                let held = rescued.entries().iter();
                held.map(|entry| (entry.path(), entry)).collect()
            };
            unchanged.retain(|path| {
                let held = held.get(path);
                held.is_some_and(|held| same_entry(held, entries[path]))
            });
        }
        let changed = entries.keys().filter(|path| !unchanged.contains(**path));
        let folders = changed.flat_map(|path| above(path)).collect();
        Ok(Could {
            run,
            entries,
            unchanged,
            folders,
            tree: OnceCell::new(),
        })
    }

    /// The commit's entry at `path`, if ckpt can have staged it. One that the
    /// tree had already was not, unless it had another name there: then it went,
    /// or is there with that name still.
    fn file(&self, path: &str) -> Option<&'r ManifestEntry> {
        let entry = self.entries.get(path)?;
        (!self.unchanged.contains(path) || !self.stayed(path)).then_some(*entry)
    }

    fn stayed(&self, path: &str) -> bool {
        let tree = self.tree.get_or_init(|| self.run.open_tree().ok());
        let found = tree
            .as_ref()
            .and_then(|tree| look(tree, &self.run.tree_path, path).ok()?);
        found.is_some_and(|found| found.is_single())
    }

    /// Can ckpt have staged anything in the folder `path`?
    fn folder(&self, path: &str) -> bool {
        self.folders.contains(path)
            || self.unchanged.iter().any(|entry| {
                let inside = entry.strip_prefix(path);
                inside.is_some_and(|rest| rest.starts_with('/')) && !self.stayed(entry)
            })
    }
}

struct Looking<'r> {
    could: Could<'r>,
    /// Those of the folders that placings wrote in that are ckpt's.
    refills: HashSet<String>,
    blobs: StoreReader,
    staged: Staged,
}

impl Looking<'_> {
    /// Look at all that is in `dir`, the folder `at` of the container.
    fn folder(&mut self, dir: &PlatformRootedDir, at: &str) -> Result<(), CheckpointError> {
        for entry in dir.root_entries()? {
            let shown = entry.name.to_string_lossy();
            let rel = match at {
                "" => shown.to_string(),
                at => format!("{at}/{shown}"),
            };
            let Some(name) = entry.name.to_str() else {
                self.staged.others.push(rel);
                continue;
            };
            if let Err(err) = self.entry(dir, name, &rel) {
                let why = format!("{rel} (it could not be looked at: {})", err.message);
                self.staged.others.push(why);
            }
        }
        Ok(())
    }

    fn entry(
        &mut self,
        dir: &PlatformRootedDir,
        name: &str,
        rel: &str,
    ) -> Result<(), CheckpointError> {
        let Some(meta) = dir.look_at(name.as_ref())? else {
            return Ok(());
        };
        let (top, path) = rel.split_once('/').unwrap_or((rel, ""));
        let in_ours = top == FILES || self.refills.contains(top);
        if meta.kind == EntryKind::Dir {
            if !in_ours || !(path.is_empty() || self.could.folder(path)) {
                self.staged.others.push(rel.to_string());
                return Ok(());
            }
            // Kept for its stream alone, ckpt's files in it are still ckpt's.
            match streams(dir, name)? {
                Some(names) => self.staged.others.push(format!("{rel} ({names})")),
                None => self.staged.folders.push(rel.to_string()),
            }
            let child = dir.open_child_root_no_xdev(name)?;
            return self.folder(&child, rel);
        }
        let entry = match in_ours && !path.is_empty() {
            true => self.could.file(path),
            false => None,
        };
        let own = match entry {
            Some(entry) => self.own(dir, name, entry, &meta)?,
            None => None,
        };
        match (own, streams(dir, name)?) {
            (Some(own), None) => {
                self.staged.files.insert(rel.to_string(), own);
            }
            (_, Some(names)) => self.staged.others.push(format!("{rel} ({names})")),
            (None, None) => self.staged.others.push(rel.to_string()),
        }
        Ok(())
    }

    /// Is the file `name` of `dir` ckpt's copy of `want`?
    fn own(
        &self,
        dir: &PlatformRootedDir,
        name: &str,
        want: &ManifestEntry,
        meta: &checkpoint_fs::EntryMeta,
    ) -> Result<Option<Own>, CheckpointError> {
        if let Some(id) = Run::staged_is(dir, name, want) {
            return Ok(Some(Own { id, whole: true }));
        }
        let ManifestEntry::File {
            hash: Some(hash),
            size,
            ..
        } = want
        else {
            return Ok(None);
        };
        if meta.kind != EntryKind::File || size.is_some_and(|size| meta.len > size) {
            return Ok(None);
        }
        if size.is_some_and(|size| size > MOST) {
            return Err(fail("ws/cannot-tell", "it is too large to compare"));
        }
        let Some((_, before)) = stat_at(dir, name)?.filter(|_| is_single(dir, name)) else {
            return Ok(None);
        };
        let budget = checkpoint_fs::ByteBudget {
            role: "recycle-staged",
            bytes: MOST,
        };
        let Some(found) = dir.look_inside(name.as_ref(), budget)? else {
            return Ok(None);
        };
        let whole = ContentHash::new(hash.clone())
            .and_then(|hash| self.blobs.blobs.read_bytes(&hash))
            .map_err(|_| {
                fail(
                    "ws/cannot-tell",
                    "the store could not give the commit's file",
                )
            })?;
        let same = stat_at(dir, name)?.is_some_and(|(_, after)| after == before);
        Ok((same && cut_short(&found, &whole)).then_some(Own {
            id: before,
            whole: false,
        }))
    }
}

/// The file has no other name. One that cannot be asked may have some.
pub(super) fn is_single(dir: &PlatformRootedDir, rel: &str) -> bool {
    #[cfg(windows)]
    return dir
        .ntfs_facts(rel)
        .is_ok_and(|facts| facts.is_some_and(|facts| facts.links == 1));
    #[cfg(not(windows))]
    return dir.open_regular_file(rel).is_ok_and(|file| {
        use std::os::unix::fs::MetadataExt;
        let about = file.and_then(|file| file.metadata().ok());
        about.is_some_and(|about| about.nlink() == 1)
    });
}

impl Run<'_> {
    /// Look at the staging folder. `None`: there is none. `Err`: it is not the
    /// folder that ckpt made, or it could not be looked at.
    pub(super) fn look_at_staging(&self) -> Result<Option<Staged>, CheckpointError> {
        let parent_path = self.parent_path();
        let parent = PlatformRootedDir::open(&parent_path)?;
        let name = self.staging_name();
        if name.is_empty() {
            return Ok(None);
        }
        let at = parent_path.join(&name);
        match parent.metadata(&name)? {
            None => return Ok(None),
            Some(meta) if meta.kind == EntryKind::Dir => {}
            Some(meta) => {
                let what = match meta.kind {
                    EntryKind::Symlink => "link",
                    _ => "file",
                };
                return Err(fail(
                    NOT_STAGED,
                    format!(
                        "a {what} is in the place of the staging folder that ckpt made at {}: it \
                         was not followed, changed or removed",
                        at.display()
                    ),
                ));
            }
        }
        let container = staging::reopen_to_empty(&parent, &parent_path, &name)?;
        let private = |tree: &str| -> Result<(), CheckpointError> {
            #[cfg(windows)]
            staging::private_tree(&container, &at, tree)?;
            let Some(why) = staging::open_to_others(&container, tree) else {
                return Ok(());
            };
            Err(fail(
                staging::CHANGED,
                format!(
                    "the staging folder {} {why}, so nothing in it was used or removed",
                    at.display()
                ),
            ))
        };
        private(FILES)?;
        let mut refills = HashSet::new();
        if [RECYCLE_PLACING, RECYCLE_ATTACHING].contains(&self.info().phase.as_str()) {
            let names = container.root_entries()?.into_iter();
            let names = names.map(|entry| entry.name.to_string_lossy().into_owned());
            // Nothing needs one of these: what is not as ckpt makes it is not ckpt's.
            refills.extend(names.filter(|name| is_refill(name) && private(name).is_ok()));
        }
        let mut looking = Looking {
            could: Could::new(self)?,
            refills,
            blobs: StoreReader::new(&self.store),
            staged: Staged {
                container: container.try_clone()?,
                files: BTreeMap::new(),
                folders: Vec::new(),
                others: Vec::new(),
            },
        };
        if let Some(names) = streams(&container, "")? {
            looking
                .staged
                .others
                .push(format!("the folder itself ({names})"));
        }
        looking.folder(&container, "")?;
        Ok(Some(looking.staged))
    }
}
