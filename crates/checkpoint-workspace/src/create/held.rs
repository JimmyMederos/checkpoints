//! The staged tree of a run that stopped, held open: what is in it is looked at
//! and read one name at a time from there, by the bytes its names have. No link
//! is followed and no mount is entered, so nothing else is taken for it.

use super::*;
use checkpoint_fs::{ByteBudget, EntryKind, EntryMeta};
use std::borrow::Cow;
use std::cell::RefCell;
use std::ffi::OsStr;

/// No file larger than this is read to be compared.
pub(crate) const MOST: u64 = 256 << 20;

/// A path in the tree as Git spells it: names with `/` between them, in any
/// bytes but those two.
pub(super) type Spelled = Vec<u8>;

/// One name of such a path, as the file system takes it.
fn native(name: &[u8]) -> Cow<'_, OsStr> {
    #[cfg(unix)]
    return Cow::Borrowed(std::os::unix::ffi::OsStrExt::from_bytes(name));
    #[cfg(not(unix))]
    Cow::Owned(String::from_utf8_lossy(name).into_owned().into())
}

/// The name that a listing gave, as Git spells it.
fn spelled(name: &OsStr) -> Spelled {
    #[cfg(unix)]
    return std::os::unix::ffi::OsStrExt::as_bytes(name).to_vec();
    #[cfg(not(unix))]
    name.to_string_lossy().into_owned().into_bytes()
}

/// `path`, for a person.
pub(super) fn shown(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

/// The folders that the entry `path` is in, the deepest first.
pub(super) fn above(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    let ends = path.iter().enumerate().rev();
    ends.filter(|(_, byte)| **byte == b'/')
        .map(|(at, _)| &path[..at])
}

fn joined(folder: &[u8], name: &[u8]) -> Spelled {
    match folder.is_empty() {
        true => name.to_vec(),
        false => [folder, b"/", name].concat(),
    }
}

/// The bytes of the regular file `name` in `dir`. `None`: it is none, or gone.
/// `Err` also: it is too large to compare.
pub(super) fn read(dir: &PlatformRootedDir, name: &OsStr) -> Result<Option<Vec<u8>>, String> {
    let said = |err: CheckpointError| format!("{}: {}", name.to_string_lossy(), err.message);
    match dir.look_at(name).map_err(said)? {
        Some(meta) if meta.kind == EntryKind::File && meta.len > MOST => Err(format!(
            "{} is too large to compare",
            name.to_string_lossy()
        )),
        Some(meta) if meta.kind == EntryKind::File => {
            let budget = ByteBudget {
                role: "staged-file",
                bytes: MOST,
            };
            dir.look_inside(name, budget).map_err(said)
        }
        _ => Ok(None),
    }
}

pub(super) struct Held {
    pub tree: PlatformRootedDir,
    /// The folder that was asked of last: Git tells the files of one together.
    last: RefCell<Option<(Spelled, PlatformRootedDir)>>,
}

impl Held {
    pub fn new(tree: PlatformRootedDir) -> Held {
        Held {
            tree,
            last: RefCell::new(None),
        }
    }

    /// What `ask` says of the folder that the entry `path` is in, and of its
    /// name there. `None`: there is no such folder (something else can be in
    /// the place of one).
    fn at<T>(
        &self,
        path: &[u8],
        ask: impl FnOnce(&PlatformRootedDir, &OsStr) -> Result<Option<T>, String>,
    ) -> Result<Option<T>, String> {
        let Some(folder) = above(path).next() else {
            return ask(&self.tree, &native(path));
        };
        let name = native(&path[folder.len() + 1..]);
        let mut last = self.last.borrow_mut();
        if last.as_ref().is_none_or(|(at, _)| at != folder) {
            *last = None;
            let mut held: Option<PlatformRootedDir> = None;
            for part in folder.split(|byte| *byte == b'/') {
                let part = native(part);
                let dir = held.as_ref().unwrap_or(&self.tree);
                let said = |err: CheckpointError| format!("{}: {}", shown(path), err.message);
                let is_folder = dir.look_at(&part).map_err(said)?;
                if is_folder.is_none_or(|meta| meta.kind != EntryKind::Dir) {
                    return Ok(None);
                }
                let Some(next) = dir.look_into(&part).map_err(said)? else {
                    return Ok(None);
                };
                held = Some(next);
            }
            *last = held.map(|dir| (folder.to_vec(), dir));
        }
        match last.as_ref() {
            Some((_, dir)) => ask(dir, &name),
            None => Ok(None),
        }
    }

    pub fn meta(&self, path: &[u8]) -> Result<Option<EntryMeta>, String> {
        self.at(path, |dir, name| {
            dir.look_at(name)
                .map_err(|err| format!("{}: {}", shown(path), err.message))
        })
    }

    pub fn read(&self, path: &[u8]) -> Result<Option<Vec<u8>>, String> {
        self.at(path, read)
    }

    /// What is in the folder `path`, as paths in the tree. Nothing, when it is
    /// no folder.
    pub fn inside(&self, path: &[u8]) -> Result<Vec<Spelled>, String> {
        let said = |err: CheckpointError| format!("{}: {}", shown(path), err.message);
        let names = self.at(path, |dir, name| {
            let folder = dir.look_at(name).map_err(said)?;
            if folder.is_none_or(|meta| meta.kind != EntryKind::Dir) {
                return Ok(None);
            }
            match dir.look_into(name).map_err(said)? {
                Some(dir) => dir.root_entries().map(Some).map_err(said),
                None => Ok(None),
            }
        })?;
        let names = names.unwrap_or_default().into_iter();
        Ok(names
            .map(|entry| joined(path, &spelled(&entry.name)))
            .collect())
    }

    /// See [`Untold`].
    pub fn untold(&self) -> Result<Untold, String> {
        let mut found = Untold::default();
        found.walk(&self.tree, b"")?;
        Ok(found)
    }
}

/// The entries of a tree that Git does not tell of. No link is followed.
#[derive(Default)]
pub(super) struct Untold {
    /// Git follows them when they lead to a folder. And a folder that something
    /// is mounted on.
    pub links: Vec<Spelled>,
    /// Repositories below the top.
    pub repositories: Vec<Spelled>,
    /// Folders with nothing but folders in them.
    pub empty: Vec<Spelled>,
}

impl Untold {
    /// Is there anything but folders in `dir`, the one at `at`?
    fn walk(&mut self, dir: &PlatformRootedDir, at: &[u8]) -> Result<bool, String> {
        let said = |path: &[u8], err: CheckpointError| format!("{}: {}", shown(path), err.message);
        let mut more = false;
        for entry in dir.root_entries().map_err(|err| said(at, err))? {
            let path = joined(at, &spelled(&entry.name));
            let kind = match entry.kind {
                // Some file systems do not say it in a listing.
                EntryKind::Unknown => match dir.look_at(&entry.name) {
                    Ok(Some(meta)) => meta.kind,
                    Ok(None) => return Err(format!("{} is gone", shown(&path))),
                    Err(err) => return Err(said(&path, err)),
                },
                kind => kind,
            };
            let repository = entry.name.eq_ignore_ascii_case(".git");
            if kind != EntryKind::Dir || repository {
                more = true;
                if repository && !at.is_empty() {
                    self.repositories.push(path);
                } else if kind != EntryKind::File {
                    self.links.push(path);
                }
                continue;
            }
            match dir.look_into(&entry.name) {
                Ok(Some(folder)) if self.walk(&folder, &path)? => more = true,
                Ok(Some(_)) => self.empty.push(path),
                Ok(None) => return Err(format!("{} is gone", shown(&path))),
                Err(err) if err.code == "fs/mount-boundary" => {
                    more = true;
                    self.links.push(path);
                }
                Err(err) => return Err(said(&path, err)),
            }
        }
        Ok(more)
    }
}

// Linux only: a name that is not UTF-8 cannot be made on APFS.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    /// The same is found where the file system does not say in a listing what an
    /// entry is (XFS without `ftype`, some network ones).
    #[test]
    fn a_tree_is_told_without_the_kinds_of_a_listing() {
        let base = std::env::temp_dir().join(format!("ckpt-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let _cleanup = checkpoint_testdir::TestDir::adopt(base.clone());
        let odd = OsStr::from_bytes(b"d\xe9");
        std::fs::create_dir_all(base.join("src").join(odd)).unwrap();
        std::fs::create_dir_all(base.join("empty/deeper")).unwrap();
        std::fs::create_dir_all(base.join("src/mine/.git")).unwrap();
        std::fs::write(base.join("top.txt"), "top").unwrap();
        std::fs::write(base.join(".git"), "gitdir: x").unwrap();
        std::fs::write(base.join("src").join(odd).join("a"), "deep").unwrap();
        std::os::unix::fs::symlink("src", base.join("link")).unwrap();
        let look = || {
            let held = Held::new(PlatformRootedDir::open(&base).unwrap());
            let mut found = held.untold().unwrap();
            found.empty.sort();
            assert_eq!(held.read(b"src/d\xe9/a").unwrap().unwrap(), b"deep");
            assert_eq!(held.read(b"top.txt").unwrap().unwrap(), b"top");
            assert_eq!(held.read(b"src/gone/a").unwrap(), None);
            // Not through a link, nor a file in a folder's place.
            assert_eq!(held.read(b"link/d\xe9/a").unwrap(), None);
            assert!(held.meta(b"top.txt/a").unwrap().is_none());
            assert_eq!(held.inside(b"empty").unwrap(), [b"empty/deeper"]);
            assert!(held.inside(b"top.txt").unwrap().is_empty());
            (found.links, found.repositories, found.empty)
        };
        let listed = look();
        let names = |names: &[&str]| -> Vec<Spelled> {
            names.iter().map(|name| name.as_bytes().to_vec()).collect()
        };
        assert_eq!(listed.0, names(&["link"]));
        assert_eq!(listed.1, names(&["src/mine/.git"]));
        assert_eq!(listed.2, names(&["empty", "empty/deeper"]));
        let unsaid = checkpoint_fs::dt_unknown_test::force_unknown_entries();
        assert_eq!(look(), listed);
        drop(unsaid);
        std::fs::remove_dir_all(base).unwrap();
    }
}
