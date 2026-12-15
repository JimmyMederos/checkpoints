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

/// An entry that did not answer, or a folder whose entries could not be
/// listed.
#[derive(Debug)]
pub(super) struct Unasked {
    pub place: Place,
    pub error: io::Error,
    id: Option<u64>,
}

impl Unasked {
    pub(super) fn whole_tree(error: io::Error) -> Unasked {
        Unasked {
            place: Vec::new(),
            error,
            id: None,
        }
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
    Directory(Arc<Node>, OsString),
    /// A file or a link, with the id the listing gave it.
    Entry(Arc<Node>, OsString, u64),
}

#[derive(Default)]
struct Queue {
    jobs: Vec<Job>,
    running: usize,
}

pub(super) struct Walk<'a> {
    root: &'a WinDir,
    look: Look,
    workers: usize,
    hook: &'a Hook<'a>,
    /// The files asked, by id: a file that moves, or has two names, is asked
    /// once. A thread claims an id before it asks, so two never open the same
    /// file against each other in the removal check.
    asked: Mutex<HashSet<u64>>,
    found: Mutex<BTreeMap<u64, Found>>,
    unasked: Mutex<BTreeMap<Place, Unasked>>,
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
            workers: workers.max(1),
            hook,
            asked: Mutex::default(),
            found: Mutex::default(),
            unasked: Mutex::default(),
            news: AtomicBool::new(false),
            queue: Mutex::default(),
            wake: Condvar::new(),
        }
    }

    /// Walk the tree until a walk meets nothing that was not asked: then
    /// every entry the last listing showed has been, and one that moved to a
    /// folder listed before it did was found there.
    pub(super) fn settle(&self) {
        for _ in 0..MAX_PASSES {
            self.news.store(false, Ordering::Relaxed);
            self.pass();
            if !self.news.load(Ordering::Relaxed) {
                return;
            }
        }
        self.no_answer(
            Vec::new(),
            None,
            io::Error::other("the tree kept changing while its entries were asked"),
        );
    }

    /// What has been found, and what did not answer.
    pub(super) fn take(&self) -> (Vec<Found>, Vec<Unasked>) {
        let found = std::mem::take(&mut *lock(&self.found));
        let unasked = std::mem::take(&mut *lock(&self.unasked));
        (
            found.into_values().collect(),
            unasked.into_values().collect(),
        )
    }

    /// Have the next [`Self::settle`] ask these again, wherever they are.
    pub(super) fn forget(&self, found: &[Found], unasked: &[Unasked]) {
        let mut asked = lock(&self.asked);
        let ids = found.iter().map(|entry| entry.id);
        for id in ids.chain(unasked.iter().filter_map(|entry| entry.id)) {
            asked.remove(&id);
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
                Job::Top => self.directory(Vec::new(), self.root.try_clone()),
                Job::Directory(parent, name) => {
                    self.directory(parent.child(&name), parent.dir.open_subdir_read(&name))
                }
                Job::Entry(parent, name, id) => {
                    self.entry(&parent, &name, id);
                    Vec::new()
                }
            };
            if !children.is_empty() {
                lock(&self.queue).jobs.extend(children);
            }
        }
    }

    /// Ask a directory, once, and list it, on every pass. The jobs for what it
    /// holds.
    fn directory(&self, place: Place, opened: io::Result<WinDir>) -> Vec<Job> {
        let dir = match opened.and_then(|dir| workspace::check_dir(&dir).map(|()| dir)) {
            Ok(dir) => dir,
            // Gone, or not a directory any more: the next listing says.
            Err(e) if is_gone(&e) || is_other_type(&e) => {
                self.changed();
                return Vec::new();
            }
            Err(e) => {
                self.no_answer(place, None, e);
                return Vec::new();
            }
        };
        if let Err(e) = self.ask_directory(&dir, &place) {
            self.no_answer(place.clone(), None, e);
        }
        let entries = match dir.entries_with_ids() {
            Ok(entries) => entries,
            Err(e) => {
                self.no_answer(place, None, e);
                return Vec::new();
            }
        };
        (self.hook)(&place);
        let node = Arc::new(Node { dir, place });
        let job = |(entry, id): (crate::DirEntryInfo, u64)| match entry.kind {
            EntryKind::Dir => Some(Job::Directory(node.clone(), entry.name)),
            _ => self
                .claim(id)
                .then(|| Job::Entry(node.clone(), entry.name, id)),
        };
        entries.into_iter().filter_map(job).collect()
    }

    /// Ask the directory itself, through a handle of its own. The walk holds
    /// `dir` besides, so the answer must name this process.
    fn ask_directory(&self, dir: &WinDir, place: &[OsString]) -> io::Result<()> {
        let file = nt_open_self(dir.raw(), FILE_READ_ATTRIBUTES, 0)?;
        let id = reference(&file)?;
        if self.claim(id) {
            self.record(place, true, id, vouched(users_of(&file)));
        }
        Ok(())
    }

    /// Ask a file or a link.
    fn entry(&self, parent: &Node, name: &OsStr, listed: u64) {
        let mut refused = None;
        if self.look == Look::RemovalBlockers {
            match removal_opens(&parent.dir, name).and_then(|file| reference(&file)) {
                Ok(id) if id == listed => return,
                Ok(_) => return self.replaced(listed),
                Err(e) if is_gone(&e) => return self.replaced(listed),
                Err(e) => refused = Some(e),
            }
        }
        let opened = open_entry(&parent.dir, name)
            .and_then(|file| Ok((reference(&file)?, workspace::attribute_tag(&file)?, file)));
        let (id, (attributes, tag), file) = match opened {
            Ok(opened) => opened,
            Err(e) if is_gone(&e) => return self.replaced(listed),
            Err(e) => return self.no_answer(parent.child(name), Some(listed), e),
        };
        if id != listed {
            return self.replaced(listed);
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
        self.record(&place, false, id, users);
        // A folder under a reparse point that is not a link (a cloud or other
        // placeholder) holds entries the walk does not open.
        if attributes & FILE_ATTRIBUTE_DIRECTORY != 0
            && attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && !is_name_surrogate(tag)
        {
            self.no_answer(place, Some(id), WorkspaceRefusal::ReparseTag(tag).into_io());
        }
    }

    /// Is `id` this thread's to ask?
    fn claim(&self, id: u64) -> bool {
        let new = lock(&self.asked).insert(id);
        if new {
            self.changed();
        }
        new
    }

    /// The name no longer holds the file `listed`: nothing was asked, and the
    /// file may be elsewhere in the tree.
    fn replaced(&self, listed: u64) {
        lock(&self.asked).remove(&listed);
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
            self.no_answer(place.to_vec(), Some(id), error);
        }
    }

    fn no_answer(&self, place: Place, id: Option<u64>, error: io::Error) {
        let entry = Unasked { place, error, id };
        lock(&self.unasked).insert(entry.place.clone(), entry);
    }
}

/// The name holds a file or a link now, not the directory listed there.
fn is_other_type(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(ERROR_DIRECTORY | ERROR_CANT_RESOLVE_FILENAME)
    )
}
