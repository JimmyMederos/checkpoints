//! When a tree last changed, as NTFS tells it (Windows parity PR 5, DESIGN
//! B8): the newest change time of any entry, and the newest number the
//! volume's change journal gave one.
//!
//! A change time can be set back by any program that may write the entry. The
//! number in the journal (the USN) cannot: setting a time back is a change and
//! moves it. So the two are read together, and a caller that has seen how far
//! the journal was at some earlier time can tell a tree that has been quiet
//! since then from one that only says so.
//!
//! Measured (DESIGN §1.5): creating, renaming or deleting an entry does not
//! move the USN of the folder it is in, but does move the folder's change
//! time; setting that back moves the USN. Folders are therefore asked like
//! files.
//!
//! Every entry is opened for its attributes and its owner only, which stops
//! no program. One that has a lease on a file is asked to let go of it, and
//! waited for within the command's limit; after that the file is unread.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use checkpoint_format::CheckpointError;
use windows_sys::Win32::Storage::FileSystem::{FILE_READ_ATTRIBUTES, READ_CONTROL, SYNCHRONIZE};

use super::facts::facts_of;
use super::pool::{drain, lock};
use super::survey::Sampled;
use super::workspace;
use super::{
    nt_open_reparse, nt_open_self, NtfsFacts, Reparse, UsnJournal, WinDir, FILE_OPEN,
    FILE_SYNCHRONOUS_IO_NONALERT,
};
use crate::backend::DirHandle;

/// What an entry is opened for: its attributes, and its owner, for which a
/// program with a lease on the file may be waited for (`wait_limit::open`).
const ACCESS: u32 = FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE;

/// 1601 to 1970, in the 100 ns ticks of a FILETIME.
const UNIX_TICKS: i64 = 116_444_736_000_000_000;

/// The time `ticks` (100 ns since 1601) stands for.
fn system_time(ticks: i64) -> SystemTime {
    let since = ticks.saturating_sub(UNIX_TICKS);
    let distance = Duration::from_nanos(since.unsigned_abs().saturating_mul(100));
    let moved = if since < 0 {
        UNIX_EPOCH.checked_sub(distance)
    } else {
        UNIX_EPOCH.checked_add(distance)
    };
    moved.unwrap_or(UNIX_EPOCH)
}

/// The newest change among some entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Newest {
    /// The newest change time, and the entry that has it.
    pub change: Option<(SystemTime, String)>,
    /// The highest USN, and the entry that has it.
    pub usn: Option<(i64, String)>,
}

impl Newest {
    fn add(&mut self, path: &str, facts: &NtfsFacts) {
        let change = system_time(facts.change_time);
        if self.change.as_ref().is_none_or(|(at, _)| change > *at) {
            self.change = Some((change, path.to_string()));
        }
        if let Some(usn) = facts.usn {
            if self.usn.as_ref().is_none_or(|(highest, _)| usn > *highest) {
                self.usn = Some((usn, path.to_string()));
            }
        }
    }
}

/// What [`changes`] found.
#[derive(Debug, Default)]
pub struct TreeChanges {
    /// Every entry, the tree's top included.
    pub entries: u64,
    /// The volume the tree is on.
    pub volume: u64,
    /// Its change journal, asked before any entry was: a change that is not in
    /// what follows has this number or a higher one.
    pub journal: Option<UsnJournal>,
    /// The tree's top alone: moving the tree changes it.
    pub top: Newest,
    /// Everything below the top.
    pub below: Newest,
    /// Entries the journal has no number for: it has not seen them change
    /// since it began, or there is no journal.
    pub unnumbered: Sampled<()>,
    /// Entries another account owns, with the owner.
    pub foreign: Sampled<String>,
    /// What could not be looked at.
    pub unread: Sampled<CheckpointError>,
}

struct Node {
    dir: WinDir,
    /// Relative to the tree, `/`-separated; empty for its top.
    path: String,
}

enum Job {
    Top(Node),
    Entry(Arc<Node>, OsString),
}

struct Walk {
    volume: u64,
    found: Mutex<TreeChanges>,
    /// Whether each owner met is this user.
    owners: Mutex<BTreeMap<String, bool>>,
}

/// Ask every entry of the tree `root`.
pub(crate) fn changes(root: &WinDir, workers: usize) -> TreeChanges {
    let top = root.try_clone().and_then(|dir| {
        // Windows may otherwise hide what a placeholder is.
        workspace::check_root(&dir)?;
        let file = nt_open_self(dir.raw(), ACCESS, FILE_SYNCHRONOUS_IO_NONALERT)?;
        let facts = facts_of(&file)?;
        Ok((dir, file, facts))
    });
    let (dir, file, facts) = match top {
        Ok(top) => top,
        Err(e) => {
            let mut found = TreeChanges::default();
            found.unread.add(".", failed(e, "."));
            return found;
        }
    };
    let walk = Walk {
        volume: facts.volume,
        found: Mutex::new(TreeChanges {
            entries: 1,
            volume: facts.volume,
            journal: facts.journal,
            ..TreeChanges::default()
        }),
        owners: Mutex::default(),
    };
    walk.note(".", &file, &facts);
    drop(file);
    let node = Node {
        dir,
        path: String::new(),
    };
    drain(workers.clamp(1, 64), Job::Top(node), &|job| match job {
        Job::Top(node) => walk.list(node),
        Job::Entry(parent, name) => walk.entry(&parent, &name),
    });
    walk.found.into_inner().unwrap_or_else(|e| e.into_inner())
}

fn failed(error: io::Error, path: &str) -> CheckpointError {
    crate::error::io(error, "look at when the entry changed", path)
}

impl Walk {
    fn list(&self, node: Node) -> Vec<Job> {
        match node.dir.entries() {
            Err(e) => {
                let path = match node.path.as_str() {
                    "" => ".",
                    path => path,
                };
                lock(&self.found).unread.add(path, failed(e, path));
                Vec::new()
            }
            Ok(entries) => {
                let parent = Arc::new(node);
                entries
                    .into_iter()
                    .map(|entry| Job::Entry(parent.clone(), entry.name))
                    .collect()
            }
        }
    }

    fn entry(&self, parent: &Node, name: &OsStr) -> Vec<Job> {
        let shown = name.to_string_lossy();
        let path = match parent.path.as_str() {
            "" => shown.into_owned(),
            above => format!("{above}/{shown}"),
        };
        match self.look(&parent.dir, name, &path) {
            Ok(None) => Vec::new(),
            Ok(Some(dir)) => self.list(Node { dir, path }),
            // Gone since the listing: its folder changed, which the next look
            // sees.
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                lock(&self.found).unread.add(&path, failed(e, &path));
                Vec::new()
            }
        }
    }

    /// The entry itself, and the folder to go on in.
    fn look(&self, dir: &WinDir, name: &OsStr, path: &str) -> io::Result<Option<WinDir>> {
        let file = nt_open_reparse(
            dir.raw(),
            name,
            ACCESS,
            FILE_OPEN,
            FILE_SYNCHRONOUS_IO_NONALERT,
            Reparse::OpenTheLink,
        )?;
        let facts = facts_of(&file)?;
        let (attributes, tag) = workspace::attribute_tag(&file)?;
        let kind = workspace::kind_from(attributes, tag)?;
        self.note(path, &file, &facts);
        lock(&self.found).entries += 1;
        if kind != workspace::Kind::Directory {
            return Ok(None);
        }
        drop(file);
        let folder = dir.open_subdir_read(name)?;
        // Not through a bind link: what is behind one is not the tree's.
        workspace::check_dir(&folder)?;
        Ok(Some(folder))
    }

    fn note(&self, path: &str, file: &File, facts: &NtfsFacts) {
        let owner = super::owner::owner_of(file).and_then(|owner| {
            let mut owners = lock(&self.owners);
            if let Some(mine) = owners.get(&owner) {
                return Ok((!*mine).then_some(owner));
            }
            let mine = super::owner::owner_is_mine(&owner)?;
            owners.insert(owner.clone(), mine);
            Ok((!mine).then_some(owner))
        });
        let mut found = lock(&self.found);
        if path == "." {
            found.top.add(path, facts);
        } else {
            found.below.add(path, facts);
        }
        // Numbers of two volumes do not compare.
        if facts.usn.is_none_or(|usn| usn <= 0) || facts.volume != self.volume {
            found.unnumbered.add(path, ());
        }
        match owner {
            Ok(None) => {}
            Ok(Some(owner)) => found.foreign.add(path, owner),
            Err(e) => found.unread.add(path, failed(e, path)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_filetime_is_read_as_the_time_it_stands_for() {
        assert_eq!(system_time(UNIX_TICKS), UNIX_EPOCH);
        let second = Duration::from_secs(1);
        assert_eq!(system_time(UNIX_TICKS + 10_000_000), UNIX_EPOCH + second);
        assert_eq!(system_time(UNIX_TICKS - 10_000_000), UNIX_EPOCH - second);
        // Nothing a program can store makes this panic or read as new.
        for odd in [0, i64::MIN, -1] {
            assert!(system_time(odd) <= UNIX_EPOCH, "{odd}");
        }
        assert!(system_time(i64::MAX) > SystemTime::now());
    }
}
