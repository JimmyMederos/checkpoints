//! Which processes hold a tree (Windows parity DESIGN B7 and B13): the
//! Windows counterpart of the `/proc` holder scan. Part of the Windows
//! backend, under its scoped `allow(unsafe_code)`.
//!
//! The question is put to each ENTRY, not to each process: NTFS's
//! `FileProcessIdsUsingFileInformation` answers, for one open file or
//! directory, every process that uses it. It needs only
//! `FILE_READ_ATTRIBUTES`, answers a standard user about every account's
//! processes, and sees what a process-centred look cannot: a working
//! directory, a directory watch, a handle of any access, a mapped view whose
//! handles are closed, a loaded DLL, a running program (each measured). It
//! does not say HOW a process uses the entry, and it answers for one data
//! stream at a time, so every named stream is asked too.
//!
//! Two looks at a tree:
//! - [`scan_everything`] (B7) asks every entry. Only this one can say
//!   [`HolderAnswer::Free`].
//! - [`scan_removal_blockers`] (B13) asks every directory, and of each file
//!   only whether the two opens a delete needs would be refused, which is a
//!   few hundred times cheaper. It cannot see a program that reads a file and
//!   shares everything, so its answer has a type of its own.
//!
//! What an answer means:
//! - Held: a process was actually seen using an entry. An error is never
//!   held.
//! - Free / Clear: every entry was asked and every answer was empty. "Every
//!   entry" is checked: the tree is listed again until a listing shows no
//!   entry that was not asked, so an entry that appears, or moves to a folder
//!   already listed, is asked too. A process that begins to use the tree
//!   after its entries were asked is not seen, as in the `/proc` scan; the
//!   rename to the trash is the check that has no such window.
//! - Cannot tell: some entry gave no answer (no permission, a delete pending,
//!   a bind link, a case-sensitive folder, a volume other than a local NTFS
//!   one, a tree that does not stop changing). The entry is named. Nothing is
//!   skipped.
//!
//! An entry that is gone when it is asked is not in the tree any more and
//! needs no answer; the listing that follows finds it if it only moved.
//!
//! THIS process is left out: the scan itself holds the directories it lists.
//! So a caller that has its own working directory or files in the tree is not
//! told so here.
//!
//! The volume is checked before anything is asked. Through a network share the
//! query SUCCEEDS and lists only the processes that came through the share
//! (measured), which would read as free.

use std::io;
use std::time::{Duration, Instant};

use checkpoint_format::CheckpointError;

use super::{owner, workspace, WinDir};

#[path = "holders/ask.rs"]
mod ask;
#[path = "holders/processes.rs"]
mod processes;
#[path = "holders/walk.rs"]
mod walk;

use processes::Process;
use walk::{Found, Hook, Look, Unasked, Walk};

/// The most unanswered entries an answer names; the count stays exact.
const SAMPLES: usize = 5;
/// Between two looks at the same entries: the first pause and the longest.
const FIRST_PAUSE: Duration = Duration::from_millis(20);
const LONGEST_PAUSE: Duration = Duration::from_millis(250);
/// How much older than the answer its pid is in a process must be to be
/// certainly the one that was seen, in FILETIME ticks: creation times come
/// from the kernel's tick clock, up to 15.6 ms behind the precise one.
const CLOCK_SLACK: i64 = 20 * 10_000;

/// How a scan runs.
#[derive(Debug, Clone, Copy)]
pub struct HolderOptions {
    /// Threads that ask. One question costs milliseconds of kernel time.
    pub workers: usize,
    /// How long to look again when every holder seen is another account's (a
    /// virus scanner, an indexer, a backup agent), has exited, or an entry
    /// gave no answer. None is ever allowed: one still there at the end
    /// holds the tree. A process of this user's is reported at once.
    pub retry: Duration,
}

impl Default for HolderOptions {
    fn default() -> Self {
        HolderOptions {
            workers: std::thread::available_parallelism().map_or(4, |n| n.get().min(16)),
            retry: Duration::from_secs(2),
        }
    }
}

/// What kind of entry a process was seen using. Windows does not say how it
/// uses it: a working directory, a watch and an open handle look alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldAs {
    Directory,
    File,
    /// A named data stream of a file or directory.
    Stream,
}

impl HeldAs {
    pub fn describe(self) -> &'static str {
        match self {
            HeldAs::Directory => "directory",
            HeldAs::File => "file",
            HeldAs::Stream => "stream",
        }
    }
}

/// A process that uses the tree: one row per process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    /// The program's file name. `None` when the process has exited since it
    /// was seen, or its pid belongs to a later one.
    pub command: Option<String>,
    /// The logon session it runs in (0: services).
    pub session: Option<u32>,
    /// The SID of its account. Windows gives a standard user only their own
    /// processes' accounts, and nobody that of `System` (pid 4, which holds
    /// what is opened through this machine's network shares).
    pub account: Option<String>,
    /// Is that this process's account? `None` when the account is not known.
    pub mine: Option<bool>,
    pub how: HeldAs,
    /// The first entry it was seen using, relative to the tree, `.` for the
    /// tree itself, and a stream as `file:stream`.
    pub path: String,
    /// How many entries it was seen using, each stream counted.
    pub entries: u64,
}

/// The entries that gave no answer.
#[derive(Debug)]
pub struct Unanswered {
    pub entries: u64,
    /// Up to five of them, with why.
    pub sample: Vec<(String, CheckpointError)>,
}

/// The processes that use the tree, never none, and what else was not
/// answered.
#[derive(Debug)]
pub struct Holders {
    pub processes: Vec<Holder>,
    pub unanswered: Unanswered,
}

/// Does any process use the tree?
#[derive(Debug)]
#[must_use]
pub enum HolderAnswer {
    Held(Holders),
    /// Every entry was asked, and no process but this one uses any.
    Free,
    /// No holder was seen, and not every entry answered. Not free.
    CannotTell(Unanswered),
}

/// Would a process stop a removal of the tree half way?
#[derive(Debug)]
#[must_use]
pub enum RemovalCheck {
    Blocked(Holders),
    /// Nothing that stops a delete. NOT the same as [`HolderAnswer::Free`]:
    /// a program that reads a file and shares everything is not seen.
    Clear,
    /// No holder was seen, and not every entry answered. Not clear.
    CannotTell(Unanswered),
}

/// What both looks come to.
enum Outcome {
    Seen(Holders),
    Nothing,
    CannotTell(Unanswered),
}

/// B7: ask every entry of `root`.
pub(crate) fn scan_everything(root: &WinDir, options: HolderOptions) -> HolderAnswer {
    match scan(root, Look::Everything, options, &|_| {}) {
        Outcome::Seen(holders) => HolderAnswer::Held(holders),
        Outcome::Nothing => HolderAnswer::Free,
        Outcome::CannotTell(why) => HolderAnswer::CannotTell(why),
    }
}

/// B13: ask every directory of `root`, and each file the two opens.
pub(crate) fn scan_removal_blockers(root: &WinDir, options: HolderOptions) -> RemovalCheck {
    match scan(root, Look::RemovalBlockers, options, &|_| {}) {
        Outcome::Seen(holders) => RemovalCheck::Blocked(holders),
        Outcome::Nothing => RemovalCheck::Clear,
        Outcome::CannotTell(why) => RemovalCheck::CannotTell(why),
    }
}

fn scan(root: &WinDir, look: Look, options: HolderOptions, hook: &Hook) -> Outcome {
    // First: on a volume that fails this, an empty answer means nothing.
    if let Err(error) = workspace::check_root(root) {
        return Outcome::CannotTell(unanswered(vec![Unasked::whole_tree(error)]));
    }
    let me = owner::current_user().ok();
    let walk = Walk::new(root, look, options.workers, hook);
    let started = Instant::now();
    let mut pause = FIRST_PAUSE;
    loop {
        walk.settle();
        let (found, unasked) = walk.take();
        if found.is_empty() && unasked.is_empty() {
            return Outcome::Nothing;
        }
        // Names only: without them every holder stays, nameless.
        let running = processes::snapshot().unwrap_or_default();
        let (processes, settled) = attribute(&found, &running, me.as_deref());
        let left = options.retry.saturating_sub(started.elapsed());
        if settled || left.is_zero() {
            let unanswered = unanswered(unasked);
            return if processes.is_empty() {
                Outcome::CannotTell(unanswered)
            } else {
                Outcome::Seen(Holders {
                    processes,
                    unanswered,
                })
            };
        }
        // Ask again what did not come out clean, wherever it is now.
        walk.forget(&found, &unasked);
        std::thread::sleep(pause.min(left));
        pause = (pause * 2).min(LONGEST_PAUSE);
    }
}

/// One row per process seen, and whether looking again is pointless: one of
/// them is this user's, and still the process that was seen.
///
/// `running` is read after the answers. A pid in an answer may since have
/// exited, or been given to a new process; a process created after the answer
/// is not the one in it. The pid is kept either way, without a name: only
/// another answer from the entry may clear it. One created so close before the
/// answer that the clocks cannot tell is named, and looked at again.
fn attribute(
    found: &[Found],
    running: &std::collections::HashMap<u32, Process>,
    me: Option<&str>,
) -> (Vec<Holder>, bool) {
    let mut settled = false;
    let mut rows: std::collections::BTreeMap<u32, Holder> = Default::default();
    for found in found {
        let place = walk::shown(&found.place);
        for used in &found.uses {
            let process = running
                .get(&used.pid)
                .filter(|process| process.created <= used.answered_at);
            let account = process.and_then(|process| process.account.clone());
            let mine = match (&account, me) {
                (Some(account), Some(me)) => Some(account == me),
                _ => None,
            };
            let certain = process.is_some_and(|process| {
                used.answered_at.saturating_sub(process.created) >= CLOCK_SLACK
            });
            settled |= certain && mine == Some(true);
            let (how, path) = match &used.stream {
                Some(stream) => (HeldAs::Stream, format!("{place}{stream}")),
                None if found.directory => (HeldAs::Directory, place.clone()),
                None => (HeldAs::File, place.clone()),
            };
            let row = rows.entry(used.pid).or_insert_with(|| Holder {
                pid: used.pid,
                command: None,
                session: None,
                account: None,
                mine: None,
                how,
                path: path.clone(),
                entries: 0,
            });
            row.entries += 1;
            if path < row.path {
                (row.how, row.path) = (how, path);
            }
            if let Some(process) = process {
                row.command.clone_from(&process.name);
                row.session = Some(process.session);
                (row.account, row.mine) = (account, mine);
            }
        }
    }
    (rows.into_values().collect(), settled)
}

fn unanswered(unasked: Vec<Unasked>) -> Unanswered {
    Unanswered {
        entries: unasked.len() as u64,
        sample: unasked
            .into_iter()
            .take(SAMPLES)
            .map(|entry| {
                let place = walk::shown(&entry.place);
                let error = crate::error::io(entry.error, "ask which processes use", &place);
                (place, error)
            })
            .collect(),
    }
}

fn malformed(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("malformed {what}"))
}

#[cfg(test)]
#[path = "holders/tests.rs"]
mod tests;
