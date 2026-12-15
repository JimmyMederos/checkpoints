//! The walk that asks: every entry of the tree, handle-relative and no-follow
//! from the held root, on a bounded pool of threads, until a listing of the
//! whole tree shows nothing that was not asked.

use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_READ_ATTRIBUTES,
};

use super::super::root::is_name_surrogate;
use super::super::{nt_open_self, workspace, WinDir, ERROR_CANT_RESOLVE_FILENAME, ERROR_DIRECTORY};
use super::ask::{open_entry, reference, removal_opens, users_of, vouched, Use, Users};
use crate::backend::{DirHandle, EntryKind, WorkspaceRefusal};

/// Listings of the whole tree before it counts as one that will not settle.
const MAX_PASSES: usize = 8;
/// More threads than this gain nothing (measured: 32 hardly beat 16).
const MOST_WORKERS: usize = 64;
/// The most entries without an answer that are kept by name.
pub(super) const SAMPLES: usize = 5;

/// An entry's names from the tree's top; none for the top itself.
pub(super) type Place = Vec<OsString>;

/// A place as a report spells it.
pub(super) fn shown(place: &[OsString]) -> String {
    if place.is_empty() {
        return ".".to_string();
    }
    let names: Vec<_> = place.iter().map(|name| name.to_string_lossy()).collect();
    names.join("/")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Look {
    /// Ask every entry.
    Everything,
    /// Ask every directory, and a file only when an open a removal needs is
    /// refused.
    RemovalBlockers,
}

/// An entry that processes use.
#[derive(Debug)]
pub(super) struct Found {
    pub place: Place,
    pub directory: bool,
    pub uses: Vec<Use>,
    id: u64,
}

#[cfg(test)]
impl Found {
    pub(super) fn for_test(place: &[&str], uses: Vec<Use>) -> Found {
        Found {
            place: place.iter().map(OsString::from).collect(),
            directory: false,
            uses,
            id: 1,
        }
    }
}

/// The entries that did not answer, and the folders that could not be listed:
/// how many, and the first few by place. Every one could fail, so their paths
/// are not kept.
#[derive(Debug, Default)]
pub(super) struct Failures {
    /// Counted by id: two failures of one entry are one, and two entries that
    /// had the same name in turn are two.
    ids: HashSet<u64>,
    /// The tree as a whole.
    whole: bool,
    pub sample: Vec<(Place, io::Error)>,
}

impl Failures {
    pub(super) fn whole_tree(error: io::Error) -> Failures {
        let mut failures = Failures::default();
        failures.add(None, Vec::new(), error);
        failures
    }

    /// `id`: `None` for the tree as a whole.
    fn add(&mut self, id: Option<u64>, place: Place, error: io::Error) {
        let new = match id {
            Some(id) => self.ids.insert(id),
            None => !std::mem::replace(&mut self.whole, true),
        };
        let at = self.sample.partition_point(|(other, _)| *other <= place);
        if new && at < SAMPLES {
            self.sample.insert(at, (place, error));
            self.sample.truncate(SAMPLES);
        }
    }

    pub(super) fn count(&self) -> u64 {
        self.ids.len() as u64 + u64::from(self.whole)
    }
}

/// What the entries asked since the last answer said.
#[derive(Debug, Default)]
pub(super) struct Answers {
    pub found: Vec<Found>,
    pub failed: Failures,
}

impl Answers {
    /// No process was seen, and no entry failed to answer.
    pub(super) fn is_clean(&self) -> bool {
        self.found.is_empty() && self.failed.count() == 0
    }
}

/// Called with each directory's place between its listing and the questions to
/// its entries. Tests change the tree there.
pub(super) type Hook<'a> = dyn Fn(&[OsString]) + Sync + 'a;

/// A directory held open while its entries are asked.
struct Node {
    dir: WinDir,
    place: Place,
}

impl Node {
    fn child(&self, name: &OsStr) -> Place {
        let mut place = self.place.clone();
        place.push(name.to_os_string());
        place
    }
}

enum Job {
    Top,
    /// A directory, with the id the listing gave it.
    Directory(Arc<Node>, OsString, u64),
    /// A file or a reparse point.
    Entry(Arc<Node>, Listed),
}

struct Listed {
    name: OsString,
    id: u64,
    /// A link, or a placeholder of some kind.
    reparse: bool,
}

#[derive(Default)]
struct Queue {
    jobs: Vec<Job>,
    running: usize,
}

/// An entry as it was asked: its id, and whether it was a reparse point.
type Asked = (u64, bool);

/// One look at the tree. A new one has asked nothing.
pub(super) struct Walk<'a> {
    root: &'a WinDir,
    look: Look,
    pub(super) workers: usize,
    hook: &'a Hook<'a>,
    /// What was asked, by id and by whether it was a reparse point then: a
    /// file that moves, or has two names, is asked once. A thread claims an
    /// entry before it asks, so two never open the same file against each
    /// other in the removal check. An entry that became a reparse point since
    /// (same id) is another one: a folder that turned into a placeholder holds
    /// entries the walk cannot list any more, and has to be refused.
    asked: Mutex<HashSet<Asked>>,
    found: Mutex<BTreeMap<u64, Found>>,
    failed: Mutex<Failures>,
    /// This pass met something no earlier one asked, or that changed under it.
    news: AtomicBool,
    queue: Mutex<Queue>,
    wake: Condvar,
}

/// A worker that panicked already fails the scan (the scope passes the
/// panic on); the data a lock guards is whole between any two statements here.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The name is no longer there.
fn is_gone(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}

impl<'a> Walk<'a> {
    pub(super) fn new(root: &'a WinDir, look: Look, workers: usize, hook: &'a Hook<'a>) -> Self {
        Walk {
            root,
            look,
            workers: workers.clamp(1, MOST_WORKERS),
            hook,
            asked: Mutex::default(),
            found: Mutex::default(),
            failed: Mutex::default(),
            news: AtomicBool::new(false),
            queue: Mutex::default(),
            wake: Condvar::new(),
        }
    }

    /// Walk the tree until a walk meets nothing that was not asked: then
    /// every entry the last listing showed has been, and one that moved to a
    /// folder listed before it did was found there.
    pub(super) fn settle(&self) -> Answers {
        let mut settled = false;
        for _ in 0..MAX_PASSES {
            self.news.store(false, Ordering::Relaxed);
            self.pass();
            settled = !self.news.load(Ordering::Relaxed);
            if settled {
                break;
            }
        }
        if !settled {
            let why = "the tree kept changing while its entries were asked";
            self.no_answer(None, Vec::new(), io::Error::other(why));
        }
        let found = std::mem::take(&mut *lock(&self.found));
        Answers {
            found: found.into_values().collect(),
            failed: std::mem::take(&mut *lock(&self.failed)),
        }
    }

    /// Have the next [`Self::settle`] ask again what did not come out clean,
    /// wherever it is by then. Its answer covers no more than that: every
    /// other entry's is as old as it was.
    pub(super) fn forget(&self, answers: &Answers) {
        let mut asked = lock(&self.asked);
        let found = answers.found.iter().map(|entry| &entry.id);
        for id in found.chain(&answers.failed.ids) {
            asked.remove(&(*id, false));
            asked.remove(&(*id, true));
        }
    }

    fn pass(&self) {
        lock(&self.queue).jobs.push(Job::Top);
        std::thread::scope(|scope| {
            for _ in 1..self.workers {
                // Fewer threads, if the system has no more to give, is slower
                // and not wrong: this one works too.
                let _ = std::thread::Builder::new().spawn_scoped(scope, || self.work());
            }
            self.work();
        });
    }

    fn work(&self) {
        /// Counts a job out even when it panics, so no other thread waits for
        /// its children for ever.
        struct Running<'w, 'a>(&'w Walk<'a>);
        impl Drop for Running<'_, '_> {
            fn drop(&mut self) {
                lock(&self.0.queue).running -= 1;
                self.0.wake.notify_all();
            }
        }
        loop {
            let job = {
                let mut queue = lock(&self.queue);
                loop {
                    // Last in, first out: few directories are open at a time.
                    if let Some(job) = queue.jobs.pop() {
                        queue.running += 1;
                        break job;
                    }
                    if queue.running == 0 {
                        return;
                    }
                    queue = self
                        .wake
                        .wait(queue)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            };
            let _running = Running(self);
            let children = match job {
                Job::Top => self.directory(Vec::new(), None, self.root.try_clone()),
                Job::Directory(parent, name, id) => {
                    let opened = parent.dir.open_subdir_read(&name);
                    self.directory(parent.child(&name), Some(id), opened)
                }
                Job::Entry(parent, entry) => {
                    self.entry(&parent, &entry);
                    Vec::new()
                }
            };
            if !children.is_empty() {
                lock(&self.queue).jobs.extend(children);
            }
        }
    }

    /// Ask a directory, once, and list it, on every pass. The jobs for what it
    /// holds. `listed`: its id in its parent's listing; the top has none.
    fn directory(&self, place: Place, listed: Option<u64>, opened: io::Result<WinDir>) -> Vec<Job> {
        let opened = opened.and_then(|dir| {
            workspace::check_dir(&dir)?;
            Ok((reference(&dir.file)?, dir))
        });
        let (id, dir) = match opened {
            Ok(opened) => opened,
            // Gone, or not a directory any more: the next listing says.
            Err(e) if is_gone(&e) || is_other_type(&e) => {
                self.changed();
                return Vec::new();
            }
            Err(e) => {
                self.no_answer(listed, place, e);
                return Vec::new();
            }
        };
        if listed.is_some_and(|listed| listed != id) {
            // Another directory has the name; the one listed may be elsewhere.
            self.changed();
        }
        if self.claim(id, false) {
            match self.ask_directory(&dir) {
                Ok(users) => self.record(&place, true, id, users),
                Err(e) => self.no_answer(Some(id), place.clone(), e),
            }
        }
        let entries = match dir.entries_with_ids() {
            Ok(entries) => entries,
            Err(e) => {
                self.no_answer(Some(id), place, e);
                return Vec::new();
            }
        };
        (self.hook)(&place);
        let node = Arc::new(Node { dir, place });
        let job = |(entry, id): (crate::DirEntryInfo, u64)| match entry.kind {
            EntryKind::Dir => Some(Job::Directory(node.clone(), entry.name, id)),
            kind => {
                let reparse = kind == EntryKind::Symlink;
                self.claim(id, reparse).then(|| {
                    let name = entry.name;
                    Job::Entry(node.clone(), Listed { name, id, reparse })
                })
            }
        };
        entries.into_iter().filter_map(job).collect()
    }

    /// Ask the directory itself, through a handle of its own. The walk holds
    /// `dir` besides, so the answer must name this process.
    fn ask_directory(&self, dir: &WinDir) -> io::Result<Users> {
        let file = nt_open_self(dir.raw(), FILE_READ_ATTRIBUTES, 0)?;
        Ok(vouched(users_of(&file)))
    }

    /// Ask a file or a reparse point.
    fn entry(&self, parent: &Node, entry: &Listed) {
        let (name, listed) = (&entry.name, entry.id);
        let mut refused = None;
        // A reparse point is always asked: what it is decides whether the
        // walk may pass it by (below), and the two opens say nothing of that.
        if self.look == Look::RemovalBlockers && !entry.reparse {
            match removal_opens(&parent.dir, name).and_then(|file| reference(&file)) {
                Ok(id) if id == listed => return,
                Ok(_) => return self.replaced(entry),
                Err(e) if is_gone(&e) => return self.replaced(entry),
                Err(e) => refused = Some(e),
            }
        }
        let opened = open_entry(&parent.dir, name)
            .and_then(|file| Ok((reference(&file)?, workspace::attribute_tag(&file)?, file)));
        let (id, (attributes, tag), file) = match opened {
            Ok(opened) => opened,
            Err(e) if is_gone(&e) => return self.replaced(entry),
            Err(e) => return self.no_answer(Some(listed), parent.child(name), e),
        };
        // Another entry has the name, or this one became (or is no longer) a
        // reparse point since it was listed: the next listing says which.
        if id != listed || (attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0) != entry.reparse {
            return self.replaced(entry);
        }
        let place = parent.child(name);
        let mut users = users_of(&file);
        // Refused as in use, and no process uses it: one that let go since, or
        // something that is no process. ACCESS_DENIED is no such claim: a
        // read-only file answers that to a write open (every Git object), so
        // the empty answer stands.
        if let Some(refused) = refused {
            if users.uses.is_empty() && refused.raw_os_error() != Some(5) {
                users.failed.get_or_insert(refused);
            }
        }
        // A link to a folder is a directory to the program that holds it.
        let directory = attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        self.record(&place, directory, id, users);
        // A folder under a reparse point that is not a link (a cloud or other
        // placeholder) holds entries the walk does not open.
        if directory && entry.reparse && !is_name_surrogate(tag) {
            let why = WorkspaceRefusal::ReparseTag(tag).into_io();
            self.no_answer(Some(id), place, why);
        }
    }

    /// Is the entry `id`, a reparse point or not, this thread's to ask?
    pub(super) fn claim(&self, id: u64, reparse: bool) -> bool {
        let new = lock(&self.asked).insert((id, reparse));
        if new {
            self.changed();
        }
        new
    }

    /// The name no longer holds the entry `listed` as it was listed: nothing
    /// was asked, and it may be elsewhere in the tree, or be something else.
    fn replaced(&self, listed: &Listed) {
        lock(&self.asked).remove(&(listed.id, listed.reparse));
        self.changed();
    }

    /// The tree has to be listed once more.
    fn changed(&self) {
        self.news.store(true, Ordering::Relaxed);
    }

    fn record(&self, place: &[OsString], directory: bool, id: u64, users: Users) {
        if !users.uses.is_empty() {
            lock(&self.found).insert(
                id,
                Found {
                    place: place.to_vec(),
                    directory,
                    uses: users.uses,
                    id,
                },
            );
        }
        if let Some(error) = users.failed {
            self.no_answer(Some(id), place.to_vec(), error);
        }
    }

    pub(super) fn no_answer(&self, id: Option<u64>, place: Place, error: io::Error) {
        lock(&self.failed).add(id, place, error);
    }
}

/// The name holds a file or a link now, not the directory listed there.
fn is_other_type(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(ERROR_DIRECTORY | ERROR_CANT_RESOLVE_FILENAME)
    )
}
