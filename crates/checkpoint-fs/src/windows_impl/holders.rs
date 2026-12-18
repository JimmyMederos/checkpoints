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
//! - [`scan_removal_blockers`] (B13) asks every directory and every reparse
//!   point, and of each file only whether the two opens a delete needs would
//!   be refused, which is far cheaper. It cannot see a program that reads a
//!   file, or uses one of its streams, and shares everything, so its answer
//!   has a type of its own.
//!
//! A third question is put to the tree as a whole ([`anything_open`]): is a
//! handle open on it or beneath it? It costs milliseconds and knows less; see
//! there.
//!
//! What an answer means:
//! - Held: a process was actually seen using an entry. An error is never
//!   held.
//! - Free / no blocker seen: ONE look asked every entry and every answer was
//!   empty, never a sum of partial looks ([`scan_as`]). "Every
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
#[path = "holders/open_check.rs"]
mod open_check;
#[path = "holders/processes.rs"]
mod processes;
#[path = "holders/walk.rs"]
mod walk;

pub(crate) use open_check::anything_open;
pub use open_check::OpenCheck;
use processes::Process;
use walk::{Failures, Found, Hook, Look, Walk};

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
    /// Threads that ask, 64 at most. One question costs milliseconds of
    /// kernel time.
    pub workers: usize,
    /// How long to wait when every holder seen is another account's (a
    /// virus scanner, an indexer, a backup agent), has exited, or an entry
    /// gave no answer. None is ever allowed: one still there at the end
    /// holds the tree. A process of this user's is reported at once.
    ///
    /// The clock starts when the first look at the tree ends. With `look` the
    /// time one look takes, a scan ends within `look` (nobody uses the tree),
    /// and at the latest within `3 * look + retry`: the first look, the wait,
    /// one more question to what was waited for (every entry, when one account
    /// holds them all), and the fresh look that alone can say nobody does.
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

/// The entries that gave no answer: at least one.
#[derive(Debug)]
pub struct Unanswered {
    pub entries: u64,
    /// Up to five of them, with why.
    pub sample: Vec<(String, CheckpointError)>,
}

/// Does any process use the tree?
#[derive(Debug)]
#[must_use]
pub enum HolderAnswer {
    Held {
        /// One row per process, never none.
        by: Vec<Holder>,
        /// What may hide more of them.
        unanswered: Option<Unanswered>,
    },
    /// Every entry was asked in one look, and no process but this one uses
    /// any.
    Free,
    /// No holder was seen, and not every entry answered. Not free.
    CannotTell(Unanswered),
}

/// Would a process stop a removal of the tree half way?
#[derive(Debug)]
#[must_use]
pub enum RemovalCheck {
    Blocked {
        /// One row per process, never none.
        by: Vec<Holder>,
        /// What may hide more of them.
        unanswered: Option<Unanswered>,
    },
    /// Nothing was seen that stops a delete. This does NOT say the tree is
    /// free, which only [`HolderAnswer::Free`] does: a program that reads a
    /// file, or uses one of its streams, and shares everything is not seen.
    NoBlockerSeen,
    /// No holder was seen, and not every entry answered.
    CannotTell(Unanswered),
}

/// What both looks come to.
enum Outcome {
    Seen(Vec<Holder>, Option<Unanswered>),
    Nothing,
    CannotTell(Unanswered),
}

/// The program names of `pids`, from one process snapshot (`ws run` names
/// what its command left running). A pid that is gone or unnamed is left out.
pub(crate) fn process_names(pids: &[u32]) -> std::collections::HashMap<u32, String> {
    let running = processes::snapshot().unwrap_or_default();
    pids.iter()
        .filter_map(|pid| Some((*pid, running.get(pid)?.name.clone()?)))
        .collect()
}

/// B7: ask every entry of `root`.
pub(crate) fn scan_everything(root: &WinDir, options: HolderOptions) -> HolderAnswer {
    match scan(root, Look::Everything, options) {
        Outcome::Seen(by, unanswered) => HolderAnswer::Held { by, unanswered },
        Outcome::Nothing => HolderAnswer::Free,
        Outcome::CannotTell(why) => HolderAnswer::CannotTell(why),
    }
}

/// B13: ask every directory of `root`, and each file the two opens.
pub(crate) fn scan_removal_blockers(root: &WinDir, options: HolderOptions) -> RemovalCheck {
    match scan(root, Look::RemovalBlockers, options) {
        Outcome::Seen(by, unanswered) => RemovalCheck::Blocked { by, unanswered },
        Outcome::Nothing => RemovalCheck::NoBlockerSeen,
        Outcome::CannotTell(why) => RemovalCheck::CannotTell(why),
    }
}

fn scan(root: &WinDir, look: Look, options: HolderOptions) -> Outcome {
    let me = owner::current_user().ok();
    scan_as(me.as_deref(), root, look, options, &|_| {})
}

/// The scan, for the account `me`.
///
/// [`Outcome::Nothing`] comes from one place: a look that began with no entry
/// marked as asked, asked every one, saw no process and met no failure. What
/// did not come out clean is asked again only to WAIT for it, which is cheap;
/// the rest was asked before that wait, so a process may have moved there, and
/// when the wait ends well the whole tree is looked at afresh.
///
/// Time: at most three times one look's, plus `options.retry` (see
/// [`HolderOptions::retry`]). The clock starts when the first look ends, and
/// once it has run out nothing is begun but the one look that could say
/// "nothing".
fn scan_as(
    me: Option<&str>,
    root: &WinDir,
    look: Look,
    options: HolderOptions,
    hook: &Hook,
) -> Outcome {
    // First, and it has this process shown placeholders: on a volume that
    // fails this, an empty answer means nothing.
    if let Err(error) = workspace::check_root(root) {
        return Outcome::CannotTell(unanswered(Failures::whole_tree(error)));
    }
    let mut waiting: Option<Instant> = None;
    let mut pause = FIRST_PAUSE;
    loop {
        let walk = Walk::new(root, look, options.workers, hook);
        let mut answers = walk.settle();
        if answers.is_clean() {
            return Outcome::Nothing;
        }
        let since = *waiting.get_or_insert_with(Instant::now);
        while !answers.is_clean() {
            // Names only: without them every holder stays, nameless. Nothing
            // to name when no process was seen, only entries without an answer.
            let running = match answers.found.is_empty() {
                true => Default::default(),
                false => processes::snapshot().unwrap_or_default(),
            };
            let (by, settled) = attribute(&answers.found, &running, me);
            let left = options.retry.saturating_sub(since.elapsed());
            if settled || left.is_zero() {
                let failed = answers.failed;
                return match (by.is_empty(), failed.count()) {
                    (true, _) => Outcome::CannotTell(unanswered(failed)),
                    (false, 0) => Outcome::Seen(by, None),
                    (false, _) => Outcome::Seen(by, Some(unanswered(failed))),
                };
            }
            walk.forget(&answers);
            std::thread::sleep(pause.min(left));
            pause = (pause * 2).min(LONGEST_PAUSE);
            answers = walk.settle();
        }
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

fn unanswered(failed: Failures) -> Unanswered {
    Unanswered {
        entries: failed.count(),
        sample: failed
            .sample
            .into_iter()
            .map(|(place, error)| {
                let place = walk::shown(&place);
                let error = crate::error::io(error, "ask which processes use", &place);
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
